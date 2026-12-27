//! One encrypted file with everything the server has. Only the recovery key
//! opens it, so it can lie anywhere.
//!
//! Layout: a first line, the length of the keyring (4 bytes), the keyring, and
//! a tar archive of the data folder, sealed in chunks.

use crate::config::Config;
use crate::control::{self, Control};
use crate::crypto::{Opener, Root, Sealer};
use crate::keys;
use crate::server::{Data, LOCK_FILE, Lock, create_private};
use anyhow::{Context, Result, bail, ensure};
use comail_protocol::connect::RecoveryKey;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;

const FIRST_LINE: &[u8] = b"slim-email-server backup 1\n";
const PURPOSE: &str = "backup";
const RUNNING: &str = "stop the server first, so the backup is consistent";

/// Write a backup to a new file.
pub fn create(config: &Config, target: &Path) -> Result<()> {
    let folder = target.parent().filter(|folder| *folder != Path::new("")).unwrap_or(Path::new("."));
    ensure!(!target.exists(), "{} exists already", target.display());
    ensure!(!folder.canonicalize()?.starts_with(config.data_dir.canonicalize()?), "put the backup outside the data folder");
    // Under another name until it is whole.
    let mut file = tempfile::NamedTempFile::new_in(folder)?;
    write(config, &mut file)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(target)?;
    Ok(())
}

pub fn write(config: &Config, out: &mut impl Write) -> Result<()> {
    let _lock = Lock::take(config)?.context(RUNNING)?;
    let data = Data::open(config)?;
    let keyring = keys::for_backup(&config.data_dir)?;
    data.control.settle()?;

    out.write_all(FIRST_LINE)?;
    out.write_all(&u32::try_from(keyring.len())?.to_be_bytes())?;
    out.write_all(&keyring)?;
    let (sealer, start) = Sealer::new(&data.root, PURPOSE);
    out.write_all(&start)?;
    let mut archive = tar::Builder::new(Sealing { sealer, out: &mut *out });
    archive.follow_symlinks(false);
    archive.mode(tar::HeaderMode::Deterministic);
    for entry in std::fs::read_dir(&config.data_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == LOCK_FILE || name == "keyring.json" {
            continue;
        }
        if entry.file_type()?.is_dir() {
            append_folder(&mut archive, Path::new(&name), &entry.path())?;
        } else {
            archive.append_path_with_name(entry.path(), &name)?;
        }
    }
    let Sealing { sealer, .. } = archive.into_inner()?;
    out.write_all(&sealer.finish())?;
    out.flush()?;
    Ok(())
}

/// Everything in the folder but the search models: they are large, the same for
/// everyone, and come back by themselves.
fn append_folder(archive: &mut tar::Builder<impl Write>, name: &Path, folder: &Path) -> Result<()> {
    archive.append_dir(name, folder)?;
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let name = name.join(entry.file_name());
        if name == Path::new("mail/models") {
            continue;
        }
        if entry.file_type()?.is_dir() {
            append_folder(archive, &name, &entry.path())?;
        } else {
            archive.append_path_with_name(entry.path(), &name)?;
        }
    }
    Ok(())
}

struct Sealing<W> {
    sealer: Sealer,
    out: W,
}

impl<W: Write> Write for Sealing<W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.out.write_all(&self.sealer.push(data))?;
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }
}

/// Unpack a backup into an empty data folder.
pub fn restore(config: &Config, source: &Path, key: &RecoveryKey) -> Result<()> {
    let mut file = File::open(source).with_context(|| format!("can't read {}", source.display()))?;
    let mut first = [0; FIRST_LINE.len()];
    file.read_exact(&mut first).ok().filter(|_| first == FIRST_LINE).context("this is not a backup of a Slim Email server")?;
    let mut length = [0; 4];
    file.read_exact(&mut length)?;
    let mut keyring = Vec::new();
    Read::by_ref(&mut file).take(u32::from_be_bytes(length).min(64 * 1024).into()).read_to_end(&mut keyring)?;
    let root = keys::recover(&keyring, key)?;

    if config.data_dir.exists() && std::fs::read_dir(&config.data_dir)?.next().is_some() {
        bail!("{} is not empty; restore into a new data folder", config.data_dir.display());
    }
    create_private(&config.data_dir)?;
    // Unpacked beside its place, so a damaged backup leaves nothing usable.
    let unpacked = tempfile::tempdir_in(&config.data_dir)?;
    unpack(&root, file, unpacked.path()).context("the backup is damaged")?;
    for entry in std::fs::read_dir(unpacked.path())? {
        let entry = entry?;
        std::fs::rename(entry.path(), config.data_dir.join(entry.file_name()))?;
    }
    drop(unpacked);
    let control = Control::open(&config.data_dir.join(control::FILE), &root.derive("control.db", b""))?;
    control.mark_restored()?;
    // Last: without it the folder doesn't open.
    keys::adopt_recovered(&config.data_dir, &config.key, &root, &keyring)
}

fn unpack(root: &Root, sealed: File, folder: &Path) -> Result<()> {
    let mut content = Opener::new(root, PURPOSE, sealed)?;
    // `unpack` refuses paths that lead out of the folder.
    tar::Archive::new(&mut content).unpack(folder)?;
    // The archive ends before the file does; read on, to notice a cut.
    std::io::copy(&mut content, &mut std::io::sink())?;
    Ok(())
}
