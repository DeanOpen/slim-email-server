//! Running in a container: whether a folder outlives it, and what its network
//! looks like. Every host mounts things its own way, so this looks at what is
//! there instead of asking.

use crate::config::{Config, KeySource};
use anyhow::{Context, Result, ensure};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

pub fn is_container() -> bool {
    ["/.dockerenv", "/run/.containerenv"].iter().any(|file| Path::new(file).exists())
        || ["KUBERNETES_SERVICE_HOST", "RUNPOD_POD_ID"].iter().any(|name| std::env::var_os(name).is_some())
}

/// Settings of the container's main process. A host's web terminal may start
/// without them.
pub fn main_process_var(name: &str) -> Option<String> {
    if !is_container() {
        return None;
    }
    let all = std::fs::read("/proc/1/environ").ok()?;
    let mut all = all.split(|byte| *byte == 0).filter_map(|entry| std::str::from_utf8(entry).ok()?.split_once('='));
    all.find(|(key, _)| *key == name).map(|(_, value)| value.to_string())
}

#[derive(Debug, PartialEq, Eq)]
struct Mount {
    at: PathBuf,
    kind: String,
}

/// The mount `path` lies in, from the text of `/proc/self/mountinfo`.
fn mount_of(mounts: &str, path: &Path) -> Option<Mount> {
    let mounts = mounts.lines().filter_map(|line| {
        let (before, after) = line.split_once(" - ")?;
        let at = before.split(' ').nth(4)?.replace("\\040", " ");
        Some(Mount { at: at.into(), kind: after.split(' ').next()?.to_string() })
    });
    // Of two at one place, the later hides the earlier.
    mounts.filter(|mount| path.starts_with(&mount.at)).max_by_key(|mount| mount.at.as_os_str().len())
}

/// Whether what is written there is gone with the container.
fn is_temporary(mount: &Mount) -> bool {
    mount.at == Path::new("/") || matches!(mount.kind.as_str(), "tmpfs" | "ramfs" | "overlay")
}

/// Refuse folders that can't keep the data, before anything is written there.
/// Both folders must exist. Returns a warning when the key gives no protection.
pub fn check_folders(config: &Config) -> Result<Option<String>> {
    let data = config.data_dir.canonicalize()?;
    tempfile::tempfile_in(&data).with_context(|| {
        format!("can't write to {}: give the user this server runs as the right to, or run it as another user", data.display())
    })?;
    let KeySource::File(key) = &config.key else { return check(config, &data, None) };
    let folder = key.parent().filter(|folder| *folder != Path::new("")).unwrap_or(Path::new("."));
    // Made later, when missing; its nearest folder is in the same mount.
    let folder = std::path::absolute(folder)?;
    let there = folder.ancestors().find(|folder| folder.exists()).context("no folder for the server key")?;
    check(config, &data, Some(&there.canonicalize()?))
}

fn check(config: &Config, data: &Path, key: Option<&Path>) -> Result<Option<String>> {
    // Only Linux has it, and there every container.
    let Ok(mounts) = std::fs::read_to_string("/proc/self/mountinfo") else { return Ok(None) };
    check_mounts(&mounts, is_container() && !config.temporary_disk, data, key)
}

fn check_mounts(mounts: &str, must_last: bool, data: &Path, key: Option<&Path>) -> Result<Option<String>> {
    let lasts = |path: &Path| !must_last || mount_of(mounts, path).is_none_or(|mount| !is_temporary(&mount));
    ensure!(
        lasts(data),
        "{} would be lost with this container: mount a volume there, or set SLIM_EMAIL_DATA_DIR to a folder in one",
        data.display()
    );
    let Some(key) = key else { return Ok(None) };
    ensure!(
        lasts(key),
        "the server key in {} would be lost with this container, and the data with it: set SLIM_EMAIL_KEY as a secret of your \
         host (make one with: openssl rand -base64 32), or mount a second volume for it",
        key.display()
    );
    let same = mount_of(mounts, data).is_some_and(|mount| Some(mount) == mount_of(mounts, key));
    Ok(same.then(|| {
        "the server key is in the same volume as the data, so a copy of that volume can be opened; \
         keep the key apart with SLIM_EMAIL_KEY or a second volume"
            .to_string()
    }))
}

/// Whether `ip` exists only inside this machine, so that links with it lead
/// nowhere.
pub fn is_inner_address(ip: Ipv4Addr) -> bool {
    is_container() && is_inner(ip, &std::fs::read_to_string("/etc/hosts").unwrap_or_default())
}

fn is_inner(ip: Ipv4Addr, hosts: &str) -> bool {
    // Docker lists the container's own address, but only if it has its own
    // network. The second is the network of Docker Desktop's machine.
    let listed = hosts.lines().filter_map(|line| line.split_whitespace().next()).any(|address| address == ip.to_string());
    listed || ip.octets()[..3] == [192, 168, 65]
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOUNTS: &str = "\
500 400 0:50 / / rw,relatime master:1 - overlay overlay rw
501 500 0:51 / /proc rw - proc proc rw
502 500 0:52 / /tmp rw - tmpfs tmpfs rw
503 500 8:1 /volumes/data/_data /data rw - ext4 /dev/sda1 rw
504 500 8:1 /volumes/keys/_data /keys rw - ext4 /dev/sda1 rw
505 500 0:60 / /workspace rw shared:1 - fuse mfs#net rw";

    #[test]
    fn folders_that_vanish_are_refused() {
        let check = |data: &str, key: Option<&str>| check_mounts(MOUNTS, true, Path::new(data), key.map(Path::new));
        assert_eq!(check("/data", Some("/keys")).unwrap(), None);
        assert_eq!(check("/workspace/slim-email", None).unwrap(), None);
        for data in ["/database", "/tmp/data", "/work"] {
            assert!(check(data, None).unwrap_err().to_string().contains("would be lost"), "{data}");
        }
        assert!(check("/workspace/data", Some("/keyring")).unwrap_err().to_string().contains("SLIM_EMAIL_KEY"));
        // Somebody else keeps the data, or this is no container.
        assert_eq!(check_mounts(MOUNTS, false, Path::new("/database"), Some(Path::new("/keys"))).unwrap(), None);
    }

    #[test]
    fn a_key_beside_the_data_gives_a_warning() {
        let check = |key: &str| check_mounts(MOUNTS, true, Path::new("/workspace/data"), Some(Path::new(key))).unwrap();
        assert!(check("/workspace/keys").unwrap().contains("same volume"));
        assert_eq!(check("/keys"), None);
    }

    #[test]
    fn a_containers_own_address_is_no_home_address() {
        let hosts = "127.0.0.1\tlocalhost\n172.17.0.2\tabc123\n";
        assert!(is_inner(Ipv4Addr::new(172, 17, 0, 2), hosts));
        assert!(is_inner(Ipv4Addr::new(192, 168, 65, 3), ""));
        assert!(!is_inner(Ipv4Addr::new(192, 168, 1, 9), hosts));
    }
}
