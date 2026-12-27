//! A copy of the data folder in an object store, for a machine whose disk
//! vanishes. Everything is encrypted before it leaves this process.
//!
//! What is in the store:
//! - `manifests/…`: the files of one generation and the chunks they consist of.
//! - `chunks/…`: pieces of databases and small files, named by their content, so
//!   only pieces that changed are sent.
//! - `files/…`: raw messages and attachments, named by their path. They never
//!   change once written, and are fetched only when somebody reads them.
//!
//! Names are keyed hashes: they tell nothing about the content.
//!
//! The [`Ledger`] names the generation that counts. It accepts a commit only
//! from the program that started last, so an old one that is still running
//! can't overwrite newer data.

mod freeze;
mod seal;

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
pub use bytes::Bytes;
use freeze::Frozen;
use futures_util::{StreamExt, TryStreamExt, stream};
use seal::Seal;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::ErrorKind;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::Mutex;

/// Small enough that a changed page costs little, large enough that a restore
/// takes few requests.
pub const CHUNK: usize = 512 * 1024;
/// Transfers at once. Each holds a chunk in memory.
const AT_ONCE: usize = 6;
/// How long pieces that no longer count are kept, so an older generation could
/// be restored by hand.
const KEEP_MS: i64 = 24 * 60 * 60 * 1000;
const KEYRING: &str = "keyring.json";
const TRIES: u32 = 4;

/// Where the pieces lie. Names have the form `folder/name`.
#[async_trait]
pub trait Store: Send + Sync {
    async fn get(&self, name: &str) -> Result<Option<Vec<u8>>>;
    async fn put(&self, name: &str, content: Bytes) -> Result<()>;
    /// A name that ends with `/` stands for everything below it.
    async fn delete(&self, names: Vec<String>) -> Result<()>;
}

/// The generation that counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Head {
    pub generation: u64,
    pub manifest: String,
    /// The keyring file as it is. It is sealed with the server key and with the
    /// recovery key, so either opens the copy.
    pub keyring: String,
}

#[async_trait]
pub trait Ledger: Send + Sync {
    /// Make `head` the one that counts, if it follows the one that did.
    async fn commit(&self, head: &Head, clean: bool) -> Result<()>;
}

/// A database with a write-ahead log.
#[derive(Clone)]
pub struct Database {
    /// Inside the data folder.
    pub path: PathBuf,
    /// Its SQLCipher key, if it is encrypted.
    pub key: Option<[u8; 32]>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Manifest {
    generation: u64,
    at: i64,
    files: BTreeMap<String, Entry>,
    /// Pieces that stopped counting, and when.
    retired: BTreeMap<String, i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    size: u64,
    chunks: Vec<String>,
}

pub struct Options {
    pub data_dir: PathBuf,
    /// Derived from the key that encrypts the data folder.
    pub key: [u8; 32],
    /// The folder whose files are fetched when they are needed. Databases in it
    /// are restored at once.
    pub on_demand: Option<PathBuf>,
}

/// What a file looked like when it was last copied.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Look {
    size: u64,
    changed: (i64, i64),
}

impl Look {
    fn is_old(&self) -> bool {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        now.as_secs() as i64 - self.changed.0 > 1
    }
}

pub struct Replica {
    options: Options,
    seal: Seal,
    store: Arc<dyn Store>,
    ledger: Arc<dyn Ledger>,
    /// Also makes sure that one copy is made at a time.
    state: Mutex<State>,
    /// Stored files that were deleted; their copies go after the next commit.
    removed: StdMutex<Vec<PathBuf>>,
    /// On-demand files whose copy is in the store.
    stored: StdMutex<HashMap<PathBuf, Look>>,
}

struct State {
    head: Head,
    manifest: Manifest,
    looks: HashMap<PathBuf, Look>,
    /// Never closed: closing a database file drops the locks SQLite has on it.
    open: HashMap<PathBuf, Arc<File>>,
    committed_once: bool,
}

/// Write the keyring of a copy into an empty data folder, so that its key can
/// be opened.
pub fn write_keyring(data_dir: &Path, head: &Head) -> Result<()> {
    std::fs::create_dir_all(data_dir)?;
    ensure!(std::fs::read_dir(data_dir)?.next().is_none(), "the data folder is not empty");
    Ok(std::fs::write(data_dir.join(KEYRING), &head.keyring)?)
}

impl Replica {
    /// Bring the data folder to the state of `head`; without one this is a new
    /// server. Call [`write_keyring`] first.
    pub async fn restore(
        options: Options,
        head: Option<Head>,
        store: Arc<dyn Store>,
        ledger: Arc<dyn Ledger>,
    ) -> Result<Arc<Replica>> {
        let seal = Seal::new(&options.key);
        let manifest = match &head {
            None => Manifest::default(),
            Some(head) => {
                let sealed = again(|| store.get(&head.manifest)).await?.context("the copy's list of files is missing")?;
                let manifest: Manifest = serde_json::from_slice(&seal.open(&head.manifest, sealed)?)?;
                ensure!(manifest.generation == head.generation, "the copy's list of files is another one");
                manifest
            }
        };
        let replica = Replica {
            seal,
            store,
            ledger,
            removed: StdMutex::default(),
            stored: StdMutex::default(),
            state: Mutex::new(State {
                head: head.unwrap_or(Head { generation: 0, manifest: String::new(), keyring: String::new() }),
                manifest,
                looks: HashMap::new(),
                open: HashMap::new(),
                committed_once: false,
            }),
            options,
        };
        replica.fetch_all().await?;
        Ok(Arc::new(replica))
    }

    async fn fetch_all(&self) -> Result<()> {
        let mut state = self.state.lock().await;
        let mut jobs = Vec::new();
        for (path, entry) in &state.manifest.files {
            let full = self.full(path)?;
            std::fs::create_dir_all(full.parent().context("a file without a folder")?)?;
            let file = Arc::new(File::create_new(&full).with_context(|| format!("{path} exists already"))?);
            file.set_len(entry.size)?;
            jobs.extend(entry.chunks.iter().enumerate().map(|(at, name)| (file.clone(), at, name.clone())));
        }
        stream::iter(jobs)
            .map(|(file, at, name)| async move {
                let sealed = again(|| self.store.get(&name)).await?.context("a piece of the copy is missing")?;
                let plain = self.seal.open(&name, sealed)?;
                tokio::task::spawn_blocking(move || file.write_all_at(&plain, (at * CHUNK) as u64)).await??;
                anyhow::Ok(())
            })
            .buffer_unordered(AT_ONCE)
            .try_collect::<()>()
            .await?;
        let paths: Vec<String> = state.manifest.files.keys().cloned().collect();
        for path in paths {
            let look = look(&std::fs::metadata(self.full(&path)?)?);
            state.looks.insert(path.into(), look);
        }
        Ok(())
    }

    pub async fn generation(&self) -> u64 {
        self.state.lock().await.head.generation
    }

    /// Copy what changed and make it count. When this returns, everything
    /// written before the call is safe outside this machine. `clean`: nothing
    /// will be written after it.
    ///
    /// It goes on when the caller stops waiting: given up between the ledger's
    /// yes and here, this program would no longer know its own generation.
    pub async fn copy(self: &Arc<Self>, databases: &[Database], clean: bool, now: i64) -> Result<Head> {
        let (this, databases) = (self.clone(), databases.to_vec());
        tokio::spawn(async move { this.copy_all(&databases, clean, now).await }).await?
    }

    async fn copy_all(&self, databases: &[Database], clean: bool, now: i64) -> Result<Head> {
        let mut state = self.state.lock().await;
        // Taken before the databases are read: they were deleted before.
        let removed = std::mem::take(&mut *self.removed.lock().unwrap());
        let result = self.copy_locked(&mut state, databases, &removed, clean, now).await;
        if result.is_err() {
            self.removed.lock().unwrap().extend(removed);
        }
        result
    }

    async fn copy_locked(
        &self,
        state: &mut State,
        databases: &[Database],
        removed: &[PathBuf],
        clean: bool,
        now: i64,
    ) -> Result<Head> {
        let (root, list) = (self.options.data_dir.clone(), databases.to_vec());
        // Frozen together, so that they fit each other.
        let frozen: Vec<(PathBuf, Frozen)> = tokio::task::spawn_blocking(move || {
            list.iter()
                // One that nothing was written to yet is no database.
                .filter(|database| std::fs::metadata(root.join(&database.path)).is_ok_and(|meta| meta.len() > 0))
                .map(|database| Ok((database.path.clone(), Frozen::new(&root.join(&database.path), database.key.as_ref())?)))
                .collect::<Result<_>>()
        })
        .await??;
        let (paths, frozen): (Vec<PathBuf>, Vec<Frozen>) = frozen.into_iter().unzip();

        // Files are written before the database names them, and copied after it
        // was frozen: each one it names is there.
        // One that is fetched during the scan may be missed by it, so only those
        // that were on disk before can be gone.
        let known: Vec<PathBuf> = self.stored.lock().unwrap().keys().cloned().collect();
        let (small, stored) = self.scan(databases)?;
        let gone: Vec<PathBuf> = known.into_iter().filter(|path| !stored.contains_key(path)).collect();
        self.store_files(&stored).await?;

        let mut files = BTreeMap::new();
        let mut looks = HashMap::new();
        for path in small.keys().chain(&paths) {
            let name = text(path)?;
            let full = self.options.data_dir.join(path);
            let is_database = paths.contains(path);
            let file = match state.open.get(path) {
                Some(file) => file.clone(),
                None => match File::open(&full) {
                    // Deleted since the scan.
                    Err(error) if error.kind() == ErrorKind::NotFound && !is_database => continue,
                    file => Arc::new(file?),
                },
            };
            if is_database {
                state.open.insert(path.clone(), file.clone());
            }
            let before = look(&file.metadata()?);
            // Clocks of file systems are coarse: a file that changed just now may
            // change again and look the same.
            if before.is_old() {
                looks.insert(path.clone(), before);
            }
            let unchanged = state.looks.get(path) == Some(&before);
            let entry = match state.manifest.files.get(&name) {
                Some(entry) if unchanged => entry.clone(),
                known => self.store_chunks(file, before.size, known).await?,
            };
            files.insert(name, entry);
        }
        for frozen in &frozen {
            frozen.check()?;
        }
        drop(frozen);

        let keyring = std::fs::read_to_string(self.options.data_dir.join(KEYRING))?;
        let same = files == state.manifest.files && keyring == state.head.keyring && state.head.generation > 0;
        // The first commit of a run always happens: it proves that this program
        // is still the one that may write.
        let head = if same && state.committed_once && !clean {
            state.head.clone()
        } else {
            let generation = state.head.generation + 1;
            let mut manifest = Manifest { generation, at: now, retired: state.manifest.retired.clone(), files };
            let used = |manifest: &Manifest| -> HashSet<String> {
                manifest.files.values().flat_map(|entry| entry.chunks.iter().cloned()).collect()
            };
            let current = used(&manifest);
            for name in used(&state.manifest).difference(&current) {
                manifest.retired.insert(name.clone(), now);
            }
            if !state.head.manifest.is_empty() {
                manifest.retired.insert(state.head.manifest.clone(), now);
            }
            manifest.retired.retain(|name, _| !current.contains(name));
            let old: Vec<String> =
                manifest.retired.iter().filter(|(_, since)| now - **since > KEEP_MS).map(|(name, _)| name.clone()).collect();
            manifest.retired.retain(|name, _| !old.contains(name));

            let name = format!("manifests/{generation:012}-{}", seal::random_name());
            let sealed = self.seal.seal(&name, serde_json::to_vec(&manifest)?)?;
            self.put(&name, sealed).await?;
            let head = Head { generation, manifest: name, keyring };
            // The answer may get lost after a yes: the ledger accepts the same
            // head twice.
            again(|| self.ledger.commit(&head, clean)).await?;
            state.head = head.clone();
            state.manifest = manifest;
            state.committed_once = true;
            if !old.is_empty() {
                // What fails here is only wasted space.
                let _ = self.store.delete(old).await;
            }
            head
        };
        state.looks = looks;

        let mut names = Vec::new();
        // Written again since: the copy is of the new one.
        for path in removed.iter().filter(|path| !stored.keys().any(|new| new.starts_with(path))) {
            let name = self.file_name(path)?;
            names.push(format!("{name}/"));
            names.push(name);
        }
        for path in &gone {
            names.push(self.file_name(path)?);
        }
        if !names.is_empty() {
            self.store.delete(names).await?;
            self.stored.lock().unwrap().retain(|path, _| !gone.contains(path));
        }
        Ok(head)
    }

    /// Fetch a stored file that isn't on disk. False: there is no copy of it.
    pub async fn fetch(&self, path: &Path) -> Result<bool> {
        let path = self.inside(path)?;
        let name = self.file_name(&path)?;
        let Some(sealed) = again(|| self.store.get(&name)).await? else { return Ok(false) };
        let plain = self.seal.open(&name, sealed)?;
        let full = self.options.data_dir.join(&path);
        let folder = full.parent().context("a file without a folder")?;
        tokio::fs::create_dir_all(folder).await?;
        // Under another name until it is whole.
        let part = folder.join(format!(".{}.part", seal::random_name()));
        tokio::fs::write(&part, plain).await?;
        let look = look(&tokio::fs::metadata(&part).await?);
        tokio::fs::rename(&part, &full).await?;
        self.stored.lock().unwrap().insert(path, look);
        Ok(true)
    }

    /// A stored file, or a folder of them, was deleted for good.
    pub fn removed(&self, path: &Path) {
        if let Ok(path) = self.inside(path) {
            self.removed.lock().unwrap().push(path);
        }
    }

    async fn put(&self, name: &str, content: Vec<u8>) -> Result<()> {
        let content = Bytes::from(content);
        again(|| self.store.put(name, content.clone())).await
    }

    async fn store_chunks(&self, file: Arc<File>, size: u64, known: Option<&Entry>) -> Result<Entry> {
        let count = size.div_ceil(CHUNK as u64) as usize;
        let known: HashSet<&String> = known.iter().flat_map(|entry| &entry.chunks).collect();
        let known = &known;
        let chunks = stream::iter(0..count)
            .map(|at| {
                let file = file.clone();
                async move {
                    let start = (at * CHUNK) as u64;
                    let length = CHUNK.min((size - start) as usize);
                    let plain = tokio::task::spawn_blocking(move || {
                        let mut plain = vec![0; length];
                        file.read_exact_at(&mut plain, start).map(|()| plain)
                    })
                    .await??;
                    let name = format!("chunks/{}", self.seal.name(&plain));
                    if !known.contains(&name) {
                        let sealed = self.seal.seal(&name, plain)?;
                        self.put(&name, sealed).await?;
                    }
                    anyhow::Ok(name)
                }
            })
            .buffered(AT_ONCE)
            .try_collect()
            .await?;
        Ok(Entry { size, chunks })
    }

    async fn store_files(&self, found: &HashMap<PathBuf, Look>) -> Result<()> {
        let new: Vec<(PathBuf, Look)> = {
            let stored = self.stored.lock().unwrap();
            found
                .iter()
                .filter(|(path, look)| stored.get(*path) != Some(look))
                .map(|(path, look)| (path.clone(), *look))
                .collect()
        };
        stream::iter(new)
            .map(|(path, look)| async move {
                let plain = match tokio::fs::read(self.options.data_dir.join(&path)).await {
                    Ok(plain) => plain,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                    Err(error) => return Err(error.into()),
                };
                let name = self.file_name(&path)?;
                let sealed = self.seal.seal(&name, plain)?;
                self.put(&name, sealed).await?;
                self.stored.lock().unwrap().insert(path, look);
                anyhow::Ok(())
            })
            // Attachments may be large, so fewer at once.
            .buffer_unordered(2)
            .try_collect()
            .await
    }

    /// The files to copy, but for the databases: those restored at once, and
    /// those fetched on demand.
    #[allow(clippy::type_complexity)]
    fn scan(&self, databases: &[Database]) -> Result<(HashMap<PathBuf, Look>, HashMap<PathBuf, Look>)> {
        let mut skip: HashSet<PathBuf> = [KEYRING, "server.lock"].iter().map(PathBuf::from).collect();
        for database in databases {
            for end in ["", "-wal", "-shm", "-journal"] {
                let mut path = database.path.clone().into_os_string();
                path.push(end);
                skip.insert(path.into());
            }
        }
        let (mut small, mut stored) = (HashMap::new(), HashMap::new());
        let mut folders = vec![PathBuf::new()];
        while let Some(folder) = folders.pop() {
            let entries = match std::fs::read_dir(self.options.data_dir.join(&folder)) {
                // Deleted since its parent was read.
                Err(error) if error.kind() == ErrorKind::NotFound && !folder.as_os_str().is_empty() => continue,
                entries => entries?,
            };
            for entry in entries {
                let entry = entry?;
                let path = folder.join(entry.file_name());
                let Ok(meta) = entry.metadata() else { continue };
                if meta.is_dir() {
                    folders.push(path);
                } else if meta.is_file() && !skip.contains(&path) && path.extension().is_none_or(|end| end != "part") {
                    let on_demand = self.options.on_demand.as_ref().is_some_and(|folder| path.starts_with(folder));
                    if on_demand { &mut stored } else { &mut small }.insert(path, look(&meta));
                }
            }
        }
        // A database nobody told us about would be copied torn.
        for path in small.keys().chain(stored.keys()) {
            ensure!(!text(path)?.ends_with("-wal"), "{} belongs to a database that isn't known", path.display());
        }
        Ok((small, stored))
    }

    /// One keyed hash per folder, so a whole folder can be deleted.
    fn file_name(&self, path: &Path) -> Result<String> {
        let mut name = String::from("files");
        let mut place = PathBuf::new();
        for part in path.components() {
            place.push(part);
            name = format!("{name}/{}", self.seal.name(text(&place)?.as_bytes()));
        }
        Ok(name)
    }

    fn inside(&self, path: &Path) -> Result<PathBuf> {
        let inner = path.strip_prefix(&self.options.data_dir).unwrap_or(path);
        ensure!(is_inner(inner), "not a file of the data folder");
        ensure!(self.options.on_demand.as_ref().is_some_and(|folder| inner.starts_with(folder)), "not a stored file");
        Ok(inner.to_path_buf())
    }

    fn full(&self, path: &str) -> Result<PathBuf> {
        ensure!(is_inner(Path::new(path)), "the copy names a file outside the data folder");
        Ok(self.options.data_dir.join(path))
    }
}

fn is_inner(path: &Path) -> bool {
    path.components().next().is_some() && path.components().all(|part| matches!(part, Component::Normal(_)))
}

fn text(path: &Path) -> Result<String> {
    Ok(path.to_str().context("a file name that isn't text")?.to_string())
}

fn look(meta: &std::fs::Metadata) -> Look {
    Look { size: meta.len(), changed: (meta.mtime(), meta.mtime_nsec()) }
}

/// The error of a program that another one has replaced. It must stop at once.
#[derive(Debug)]
pub struct Replaced;

impl std::fmt::Display for Replaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another copy of this server has taken over")
    }
}

impl std::error::Error for Replaced {}

/// Networks fail for moments. A replaced program doesn't try again.
async fn again<T, F: Future<Output = Result<T>>>(run: impl Fn() -> F) -> Result<T> {
    let mut wait = std::time::Duration::from_millis(200);
    for _ in 1..TRIES {
        match run().await {
            Err(error) if !error.is::<Replaced>() => tokio::time::sleep(wait).await,
            result => return result,
        }
        wait *= 3;
    }
    match run().await {
        Ok(value) => Ok(value),
        Err(error) if error.is::<Replaced>() => bail!(error),
        Err(error) => Err(error),
    }
}
