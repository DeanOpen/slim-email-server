//! The key everything on disk is encrypted with, and who can open it.
//!
//! `keyring.json` in the data folder holds that key twice: sealed with the
//! server key, which lies outside the data folder, and sealed with the
//! recovery key, which only the owner has. Neither copy opens anything alone.

use crate::config::KeySource;
use crate::crypto::{self, Root};
use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use comail_protocol::connect::RecoveryKey;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

const FILE: &str = "keyring.json";

#[derive(Serialize, Deserialize)]
struct Keyring {
    version: u32,
    /// Names the server key in the system's keychain.
    id: String,
    /// Base64.
    server: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery: Option<String>,
}

/// Opens the data, or makes the keys for a new, empty data folder.
pub fn open_or_create(data_dir: &Path, source: &KeySource) -> Result<Root> {
    let file = data_dir.join(FILE);
    if file.exists() {
        let ring = read(&std::fs::read(&file)?)?;
        let server =
            load(source, &ring.id, data_dir)?.context("the server key is missing: restore a backup with your recovery key")?;
        let root = unseal(&server, "server", &ring.server).context("this is not the server key the data was made with")?;
        return Ok(root);
    }
    ensure!(!data_dir.join(crate::control::FILE).exists(), "the data folder has lost its {FILE}");
    let root = Root::new(crypto::random());
    adopt(data_dir, source, &root, None)?;
    Ok(root)
}

/// Write a keyring for `root` with a server key of this machine.
fn adopt(data_dir: &Path, source: &KeySource, root: &Root, recovery: Option<String>) -> Result<()> {
    let id = crypto::random_id();
    // A key file may be there already: put there by the owner, or left by a
    // first start that was interrupted.
    let server = match load(source, &id, data_dir)? {
        Some(server) => server,
        None => create(source, &id)?,
    };
    write(data_dir, &Keyring { version: 1, id, server: seal(&server, "server", root), recovery })
}

/// Make a new recovery key; the one before stops working.
pub fn new_recovery_key(data_dir: &Path, root: &Root) -> Result<RecoveryKey> {
    let key = RecoveryKey::from_bytes(crypto::random());
    let mut ring = read(&std::fs::read(data_dir.join(FILE))?)?;
    ring.recovery = Some(seal(&Root::new(*key.bytes()), "recovery", root));
    write(data_dir, &ring)?;
    Ok(key)
}

/// The keyring as it goes into a backup.
pub fn for_backup(data_dir: &Path) -> Result<Vec<u8>> {
    let bytes = std::fs::read(data_dir.join(FILE))?;
    ensure!(read(&bytes)?.recovery.is_some(), "the server has no owner yet, so there is nothing to back up");
    Ok(bytes)
}

/// Open a backup's keyring with the recovery key.
pub fn recover(keyring: &[u8], key: &RecoveryKey) -> Result<Root> {
    let sealed = read(keyring)?.recovery.context("this backup has no recovery key")?;
    unseal(&Root::new(*key.bytes()), "recovery", &sealed).context("this is not the recovery key of this backup")
}

/// Let this machine open recovered data. The recovery key stays valid.
pub fn adopt_recovered(data_dir: &Path, source: &KeySource, root: &Root, keyring: &[u8]) -> Result<()> {
    adopt(data_dir, source, root, read(keyring)?.recovery)
}

fn read(bytes: &[u8]) -> Result<Keyring> {
    let ring: Keyring = serde_json::from_slice(bytes).with_context(|| format!("{FILE} is damaged"))?;
    ensure!(ring.version == 1, "{FILE} is from a newer version");
    Ok(ring)
}

fn write(data_dir: &Path, ring: &Keyring) -> Result<()> {
    let mut new = tempfile::NamedTempFile::new_in(data_dir)?;
    new.write_all(&serde_json::to_vec(ring)?)?;
    new.as_file().sync_all()?;
    new.persist(data_dir.join(FILE))?;
    Ok(())
}

fn seal(with: &Root, who: &str, root: &Root) -> String {
    URL_SAFE_NO_PAD.encode(with.key("keyring").seal(who, root.bytes()))
}

fn unseal(with: &Root, who: &str, sealed: &str) -> Result<Root> {
    let bytes = with.key("keyring").open(who, &URL_SAFE_NO_PAD.decode(sealed)?)?;
    Ok(Root::new(bytes.try_into().ok().context("the key has a wrong length")?))
}

fn parse(text: &str) -> Result<Root> {
    let text = text.trim();
    // The second is what `openssl rand -base64 32` prints.
    let bytes = URL_SAFE_NO_PAD.decode(text).or_else(|_| STANDARD.decode(text)).ok().and_then(|bytes| bytes.try_into().ok());
    Ok(Root::new(bytes.context("the server key is damaged")?))
}

/// Whether `SLIM_EMAIL_KEY` can be a key. The error doesn't repeat it.
pub fn check_given(text: &str) -> Result<()> {
    parse(text).map(|_| ()).ok().context("SLIM_EMAIL_KEY must be 32 random bytes; make them with: openssl rand -base64 32")
}

/// Whether a server with an owner has its data in this folder. Needs no key.
pub fn has_owner(data_dir: &Path) -> bool {
    std::fs::read(data_dir.join(FILE)).ok().and_then(|bytes| read(&bytes).ok()).is_some_and(|ring| ring.recovery.is_some())
}

fn keychain(id: &str) -> Result<keyring::Entry> {
    keyring::Entry::new("slim-email-server", id).context("can't reach this system's keychain")
}

fn load(source: &KeySource, id: &str, data_dir: &Path) -> Result<Option<Root>> {
    match source {
        KeySource::Given(key) => Ok(Some(parse(key.expose())?)),
        KeySource::Keychain => match keychain(id)?.get_password() {
            Ok(text) => Ok(Some(parse(&text)?)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(error).context("can't read this system's keychain"),
        },
        KeySource::File(file) => {
            let file = outside(file, data_dir)?;
            if !file.exists() {
                return Ok(None);
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if std::fs::metadata(&file)?.permissions().mode() & 0o077 != 0 {
                    bail!("other users can read {}: run chmod 600 on it", file.display());
                }
            }
            let text = std::fs::read_to_string(&file).with_context(|| format!("can't read {}", file.display()))?;
            Ok(Some(parse(&text)?))
        }
    }
}

fn create(source: &KeySource, id: &str) -> Result<Root> {
    let text = crypto::random_secret();
    match source {
        KeySource::Given(_) => bail!("SLIM_EMAIL_KEY is empty"),
        KeySource::Keychain => keychain(id)?.set_password(&text).context("can't write to this system's keychain")?,
        KeySource::File(file) => {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut new = options.open(file).with_context(|| format!("can't create {}", file.display()))?;
            writeln!(new, "{text}")?;
            new.sync_all()?;
        }
    }
    parse(&text)
}

/// The key file's real path, which must not be in the data folder: a copy of
/// that folder alone must not open.
fn outside(file: &Path, data_dir: &Path) -> Result<PathBuf> {
    let name = file.file_name().context("the key path names no file")?;
    let parent = file.parent().filter(|parent| *parent != Path::new("")).unwrap_or(Path::new("."));
    let data_dir = data_dir.canonicalize().context("no data folder")?;
    if !parent.exists() {
        // Checked before anything is made.
        let parent = std::path::absolute(parent)?;
        let there = parent.ancestors().find(|folder| folder.exists()).context("the key's folder can't be made")?;
        let real = there.canonicalize()?;
        ensure!(!real.starts_with(&data_dir), "the server key must be outside the data folder ({})", data_dir.display());
        std::fs::create_dir_all(&parent).with_context(|| format!("can't create {}", parent.display()))?;
    }
    let file = parent.canonicalize()?.join(name);
    if file.starts_with(&data_dir) || file.canonicalize().is_ok_and(|real| real.starts_with(&data_dir)) {
        bail!("the server key must be outside the data folder ({})", data_dir.display());
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, PathBuf, KeySource) {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let source = KeySource::File(dir.path().join("keys/server.key"));
        (dir, data, source)
    }

    #[test]
    fn data_opens_only_with_its_server_key() {
        let (dir, data, source) = setup();
        let root = open_or_create(&data, &source).unwrap();
        assert_eq!(open_or_create(&data, &source).unwrap().bytes(), root.bytes());
        let other = KeySource::File(dir.path().join("keys/other.key"));
        assert!(open_or_create(&data, &other).is_err());
        create(&other, "").unwrap();
        assert!(open_or_create(&data, &other).is_err());
        // The data folder doesn't hold the key itself.
        let ring = std::fs::read_to_string(data.join(FILE)).unwrap();
        assert!(!ring.contains(&URL_SAFE_NO_PAD.encode(root.bytes())));
    }

    #[test]
    fn the_recovery_key_opens_it_on_a_new_machine() {
        let (_dir, data, source) = setup();
        let root = open_or_create(&data, &source).unwrap();
        assert!(for_backup(&data).is_err());
        let old = new_recovery_key(&data, &root).unwrap();
        let key = new_recovery_key(&data, &root).unwrap();
        let ring = for_backup(&data).unwrap();
        assert!(recover(&ring, &old).is_err());
        assert_eq!(recover(&ring, &key).unwrap().bytes(), root.bytes());

        let (_dir, data, source) = setup();
        adopt_recovered(&data, &source, &root, &ring).unwrap();
        assert_eq!(open_or_create(&data, &source).unwrap().bytes(), root.bytes());
        assert!(recover(&for_backup(&data).unwrap(), &key).is_ok());
    }

    #[test]
    fn the_key_file_stays_out_of_the_data() {
        let (_dir, data, _) = setup();
        for inside in ["server.key", "keys/server.key", "keys/../server.key"] {
            assert!(open_or_create(&data, &KeySource::File(data.join(inside))).is_err(), "{inside}");
        }
        assert_eq!(std::fs::read_dir(&data).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn the_key_file_is_private_and_no_link_into_the_data() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, data, source) = setup();
        open_or_create(&data, &source).unwrap();
        let file = dir.path().join("keys/server.key");
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(open_or_create(&data, &source).is_err());

        std::fs::write(data.join("inside"), "x").unwrap();
        let link = dir.path().join("link.key");
        std::os::unix::fs::symlink(data.join("inside"), &link).unwrap();
        assert!(open_or_create(&data, &KeySource::File(link)).is_err());
    }
}
