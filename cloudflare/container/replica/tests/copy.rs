use anyhow::{Result, bail};
use async_trait::async_trait;
use rusqlite::Connection;
use slim_email_replica::*;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

const KEY: [u8; 32] = [7; 32];
const COPY_KEY: [u8; 32] = [9; 32];
const DAY: i64 = 24 * 60 * 60 * 1000;

/// A bucket, and the ledger's rule: only the program that started last counts.
#[derive(Default)]
struct Cloud {
    objects: Mutex<BTreeMap<String, Vec<u8>>>,
    head: Mutex<Option<Head>>,
    holder: AtomicI64,
    puts: AtomicI64,
    gets: AtomicI64,
    /// Fail everything after this many more puts.
    fuse: AtomicI64,
}

struct Session(Arc<Cloud>, i64);

#[async_trait]
impl Store for Session {
    async fn get(&self, name: &str) -> Result<Option<Vec<u8>>> {
        self.0.gets.fetch_add(1, SeqCst);
        Ok(self.0.objects.lock().unwrap().get(name).cloned())
    }

    async fn put(&self, name: &str, content: Bytes) -> Result<()> {
        if self.0.fuse.load(SeqCst) > 0 && self.0.fuse.fetch_sub(1, SeqCst) == 1 {
            self.0.fuse.store(1, SeqCst);
            return Err(Replaced.into());
        }
        self.0.puts.fetch_add(1, SeqCst);
        self.0.objects.lock().unwrap().insert(name.into(), content.into());
        Ok(())
    }

    async fn delete(&self, names: Vec<String>) -> Result<()> {
        let hit = |object: &String| names.iter().any(|name| object == name || (name.ends_with('/') && object.starts_with(name)));
        self.0.objects.lock().unwrap().retain(|object, _| !hit(object));
        Ok(())
    }
}

#[async_trait]
impl Ledger for Session {
    async fn commit(&self, head: &Head, _clean: bool) -> Result<()> {
        let mut current = self.0.head.lock().unwrap();
        let generation = current.as_ref().map_or(0, |head| head.generation);
        if self.0.holder.load(SeqCst) != self.1 || (head.generation != generation + 1 && current.as_ref() != Some(head)) {
            bail!(Replaced);
        }
        *current = Some(head.clone());
        Ok(())
    }
}

struct Machine {
    folder: tempfile::TempDir,
    replica: Arc<Replica>,
}

impl Machine {
    /// A new, empty disk.
    async fn start(cloud: &Arc<Cloud>) -> Machine {
        let folder = tempfile::tempdir().unwrap();
        let session = Arc::new(Session(cloud.clone(), cloud.holder.fetch_add(1, SeqCst) + 1));
        let head = cloud.head.lock().unwrap().clone();
        match &head {
            Some(head) => write_keyring(folder.path(), head).unwrap(),
            None => std::fs::write(folder.path().join("keyring.json"), "ring 1").unwrap(),
        }
        let options = Options { data_dir: folder.path().into(), key: COPY_KEY, on_demand: Some("mail".into()) };
        let replica = Replica::restore(options, head, session.clone(), session).await.unwrap();
        Machine { folder, replica }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.folder.path().join(name)
    }

    fn db(&self) -> Connection {
        std::fs::create_dir_all(self.path("mail")).unwrap();
        let conn = Connection::open(self.path("mail/mail.db")).unwrap();
        conn.pragma_update(None, "key", format!("x'{}'", "07".repeat(32))).unwrap();
        conn.busy_timeout(std::time::Duration::from_secs(20)).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute_batch("CREATE TABLE IF NOT EXISTS t(id INTEGER PRIMARY KEY, a TEXT, b INTEGER)").unwrap();
        conn
    }

    async fn copy(&self, now: i64) -> Result<Head> {
        self.replica.copy(&[Database { path: "mail/mail.db".into(), key: Some(KEY) }], false, now).await
    }

    fn write(&self, name: &str, content: &str) {
        std::fs::create_dir_all(self.path(name).parent().unwrap()).unwrap();
        std::fs::write(self.path(name), content).unwrap();
    }
}

fn rows(conn: &Connection) -> i64 {
    let whole: String = conn.query_row("PRAGMA integrity_check", [], |row| row.get(0)).unwrap();
    assert_eq!(whole, "ok");
    conn.query_row("SELECT count(*) FROM t", [], |row| row.get(0)).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn everything_comes_back_on_an_empty_disk() {
    let cloud = Arc::new(Cloud::default());
    let first = Machine::start(&cloud).await;
    first.write("mail/raw/1/a.eml", "SECRET letter");
    first.write("blobs/x", "SECRET upload");
    let db = first.db();
    db.execute("INSERT INTO t(a) VALUES ('SECRET row')", []).unwrap();
    first.copy(0).await.unwrap();
    // Only in the log when the machine vanishes, and not copied.
    db.execute("INSERT INTO t(a) VALUES ('late')", []).unwrap();
    drop((db, first));

    for (name, content) in cloud.objects.lock().unwrap().iter() {
        assert!(!content.windows(6).any(|part| part == b"SECRET"), "{name} is readable");
        assert!(!name.contains("eml") && !name.contains("mail"), "{name} tells something");
    }

    let gets = cloud.gets.load(SeqCst);
    let second = Machine::start(&cloud).await;
    assert_eq!(rows(&second.db()), 1);
    assert_eq!(std::fs::read_to_string(second.path("blobs/x")).unwrap(), "SECRET upload");
    assert_eq!(cloud.gets.load(SeqCst) - gets, 3, "a list, a database and an upload");

    // The letter comes when somebody asks.
    let letter = second.path("mail/raw/1/a.eml");
    assert!(!letter.exists());
    assert!(second.replica.fetch(&letter).await.unwrap());
    assert_eq!(std::fs::read_to_string(&letter).unwrap(), "SECRET letter");
    assert!(!second.replica.fetch(&second.path("mail/raw/1/other.eml")).await.unwrap());
    assert!(second.replica.fetch(Path::new("/etc/passwd")).await.is_err());
    assert!(second.replica.fetch(&second.path("mail/../keyring.json")).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn only_changes_are_sent() {
    let cloud = Arc::new(Cloud::default());
    let machine = Machine::start(&cloud).await;
    let mut db = machine.db();
    let tx = db.transaction().unwrap();
    for _ in 0..6000 {
        tx.execute("INSERT INTO t(a) VALUES (hex(randomblob(400)))", []).unwrap();
    }
    tx.commit().unwrap();
    machine.copy(0).await.unwrap();
    let all = cloud.puts.load(SeqCst);
    assert!(all > 8, "{all}");
    let head = machine.copy(1).await.unwrap();
    assert_eq!(cloud.puts.load(SeqCst), all, "nothing changed");
    assert_eq!(head.generation, 1);
    db.execute("UPDATE t SET b = 1 WHERE id = 3000", []).unwrap();
    machine.copy(2).await.unwrap();
    // The page, the file's first page, and the list.
    assert!(cloud.puts.load(SeqCst) - all <= 4);

    // A new machine knows what is there already.
    drop(db);
    let next = Machine::start(&cloud).await;
    let before = cloud.puts.load(SeqCst);
    next.db().execute("UPDATE t SET b = 2 WHERE id = 3000", []).unwrap();
    next.copy(3).await.unwrap();
    assert!(cloud.puts.load(SeqCst) - before <= 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_made_under_constant_writing_is_whole() {
    let cloud = Arc::new(Cloud::default());
    let machine = Machine::start(&cloud).await;
    drop(machine.db());
    let stop = Arc::new(AtomicBool::new(false));
    let written = Arc::new(AtomicI64::new(0));
    let writer = {
        let (stop, written, mut db) = (stop.clone(), written.clone(), machine.db());
        std::thread::spawn(move || {
            while !stop.load(SeqCst) && written.load(SeqCst) < 100_000 {
                let tx = db.transaction().unwrap();
                for _ in 0..20 {
                    tx.execute("INSERT INTO t(a) VALUES (hex(randomblob(300)))", []).unwrap();
                }
                tx.commit().unwrap();
                written.fetch_add(20, SeqCst);
                // Often enough to meet every step of a copy, without filling
                // the disk.
                std::thread::sleep(std::time::Duration::from_millis(3));
            }
        })
    };
    for round in 0..12 {
        let before = written.load(SeqCst);
        machine.copy(round).await.unwrap();
        let after = written.load(SeqCst);
        // Without taking over: this only looks at what a new machine would get.
        let session = Arc::new(Session(cloud.clone(), 0));
        let folder = tempfile::tempdir().unwrap();
        let head = cloud.head.lock().unwrap().clone();
        let options = Options { data_dir: folder.path().into(), key: COPY_KEY, on_demand: Some("mail".into()) };
        let replica = Replica::restore(options, head, session.clone(), session).await.unwrap();
        let copied = rows(&Machine { folder, replica }.db());
        assert!(copied % 20 == 0 && copied >= before && copied <= after + 20, "{before} <= {copied} <= {after}");
    }
    stop.store(true, SeqCst);
    writer.join().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_dies_half_way_leaves_the_last_whole_copy() {
    let cloud = Arc::new(Cloud::default());
    let machine = Machine::start(&cloud).await;
    machine.db().execute("INSERT INTO t(a) VALUES ('1')", []).unwrap();
    machine.copy(0).await.unwrap();
    for puts in 1..4 {
        let db = machine.db();
        for _ in 0..3000 {
            db.execute("INSERT INTO t(a) VALUES (hex(randomblob(400)))", []).unwrap();
        }
        cloud.fuse.store(puts, SeqCst);
        assert!(machine.copy(1).await.is_err());
        cloud.fuse.store(0, SeqCst);
        assert_eq!(cloud.head.lock().unwrap().as_ref().unwrap().generation, 1);
    }
    drop(machine);
    assert_eq!(rows(&Machine::start(&cloud).await.db()), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_machine_can_write_no_more() {
    let cloud = Arc::new(Cloud::default());
    let old = Machine::start(&cloud).await;
    old.db().execute("INSERT INTO t(a) VALUES ('1')", []).unwrap();
    old.copy(0).await.unwrap();
    let new = Machine::start(&cloud).await;
    old.db().execute("INSERT INTO t(a) VALUES ('from the old one')", []).unwrap();
    assert!(old.copy(1).await.unwrap_err().is::<Replaced>());
    new.db().execute_batch("INSERT INTO t(a) VALUES ('2'); INSERT INTO t(a) VALUES ('3')").unwrap();
    new.copy(1).await.unwrap();
    assert_eq!(rows(&Machine::start(&cloud).await.db()), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn files_that_vanish_meanwhile_dont_stop_a_copy() {
    let cloud = Arc::new(Cloud::default());
    let machine = Machine::start(&cloud).await;
    drop(machine.db());
    let stop = Arc::new(AtomicBool::new(false));
    let folders = [machine.path("mail/raw"), machine.path("small")];
    let writer = std::thread::spawn({
        let stop = stop.clone();
        move || {
            while !stop.load(SeqCst) {
                for folder in &folders {
                    for name in ["1/a", "1/b", "2/a"] {
                        std::fs::create_dir_all(folder.join(name).parent().unwrap()).unwrap();
                        std::fs::write(folder.join(name), name).unwrap();
                    }
                    std::fs::remove_dir_all(folder).unwrap();
                }
            }
        }
    });
    for round in 0..100 {
        machine.copy(round).await.unwrap();
    }
    stop.store(true, SeqCst);
    writer.join().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn deleted_mail_leaves_the_store() {
    let cloud = Arc::new(Cloud::default());
    let machine = Machine::start(&cloud).await;
    drop(machine.db());
    for name in ["mail/raw/1/a", "mail/raw/1/b", "mail/raw/2/a", "mail/raw/2/b"] {
        machine.write(name, name);
    }
    machine.copy(0).await.unwrap();
    let files = || cloud.objects.lock().unwrap().keys().filter(|name| name.starts_with("files/")).count();
    assert_eq!(files(), 4);
    std::fs::remove_file(machine.path("mail/raw/1/a")).unwrap();
    machine.copy(1).await.unwrap();
    assert_eq!(files(), 3);

    // The next machine never had the files on its disk.
    let next = Machine::start(&cloud).await;
    drop(next.db());
    next.replica.removed(&next.path("mail/raw/2"));
    assert_eq!(files(), 3, "not before the database says so too");
    next.copy(2).await.unwrap();
    assert_eq!(files(), 1);

    // Old pieces and lists go after a day.
    let lists =
        || cloud.objects.lock().unwrap().keys().filter(|name| name.starts_with("manifests/")).cloned().collect::<Vec<_>>();
    let before = lists();
    next.db().execute("INSERT INTO t(a) VALUES ('x')", []).unwrap();
    next.copy(3 * DAY).await.unwrap();
    assert_eq!(Some(&lists()[0]), before.last(), "the last one before is kept for a day");
    assert_eq!(lists().len(), 2);
    assert_eq!(rows(&Machine::start(&cloud).await.db()), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn changed_pieces_and_other_keys_are_refused() {
    let cloud = Arc::new(Cloud::default());
    let machine = Machine::start(&cloud).await;
    drop(machine.db());
    machine.copy(0).await.unwrap();
    let head = cloud.head.lock().unwrap().clone();
    let try_with = async |key: [u8; 32]| {
        let folder = tempfile::tempdir().unwrap();
        let session = Arc::new(Session(cloud.clone(), 9));
        let options = Options { data_dir: folder.path().into(), key, on_demand: None };
        Replica::restore(options, head.clone(), session.clone(), session).await.map(drop)
    };
    assert!(try_with([1; 32]).await.is_err());
    try_with(COPY_KEY).await.unwrap();
    for (name, content) in cloud.objects.lock().unwrap().iter_mut() {
        if name.starts_with("chunks/") {
            content[10] ^= 1;
        }
    }
    assert!(try_with(COPY_KEY).await.is_err());
}
