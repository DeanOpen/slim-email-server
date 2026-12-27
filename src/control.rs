//! control.db: the owner, their devices, codes, the certificate and the mail
//! passwords. The whole file is encrypted; codes and tokens are also hashed.

use crate::crypto;
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

pub const FILE: &str = "control.db";

const MINUTE: i64 = 60_000;
const DAY: i64 = 24 * 60 * MINUTE;
/// How long a link that adds a device works.
/// For a link shown on another device.
pub const PAIRING_TTL: i64 = 2 * MINUTE;
/// For a link made at the server's machine, which may have to be copied from
/// one screen to another.
pub const MACHINE_PAIRING_TTL: i64 = 10 * MINUTE;
/// How long a setup link works. Another can be made on the server's machine.
pub const SETUP_TTL: i64 = DAY;
/// A device unused for this long must sign in again.
pub const DEVICE_IDLE: i64 = 180 * DAY;
const MOST_DEVICES: i64 = 20;

/// Each entry brings the database from the version before it to its own.
const MIGRATIONS: &[&str] = &[
    "
CREATE TABLE meta (name TEXT PRIMARY KEY, value ANY NOT NULL) STRICT;
CREATE TABLE owner (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    login TEXT NOT NULL,
    password_hash TEXT NOT NULL
) STRICT;
CREATE TABLE devices (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    token_hash BLOB NOT NULL UNIQUE,
    created_at INTEGER NOT NULL,
    last_seen INTEGER NOT NULL
) STRICT;
-- Codes in links. Each works once.
CREATE TABLE codes (
    code_hash BLOB PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('setup', 'pair')),
    -- The device that asked for it; none for one made on the server's machine.
    device_id TEXT REFERENCES devices(id) ON DELETE CASCADE,
    expires_at INTEGER NOT NULL
) STRICT;
CREATE TABLE credentials (name TEXT PRIMARY KEY, secret TEXT NOT NULL) STRICT;
",
    "
-- Who gets notifications: see src/notifications.rs.
CREATE TABLE subscriptions (
    id TEXT PRIMARY KEY,
    device_id TEXT NOT NULL UNIQUE REFERENCES devices(id) ON DELETE CASCADE,
    token_hash BLOB UNIQUE,
    -- Of the token made last. It takes over when it is first used.
    next_hash BLOB UNIQUE,
    transport TEXT NOT NULL,
    platform TEXT NOT NULL,
    -- With a relay: what text is encrypted to, the relay, and the device's
    -- address there.
    public_key TEXT,
    relay TEXT,
    relay_address TEXT,
    show TEXT NOT NULL,
    accounts TEXT,
    scope TEXT NOT NULL,
    tabs TEXT,
    -- The last one given out.
    cursor INTEGER NOT NULL,
    used_at INTEGER NOT NULL
) STRICT;
CREATE TABLE notices (
    subscription_id TEXT NOT NULL REFERENCES subscriptions(id) ON DELETE CASCADE,
    cursor INTEGER NOT NULL,
    message INTEGER,
    news TEXT NOT NULL,
    sent INTEGER NOT NULL,
    added_at INTEGER NOT NULL,
    PRIMARY KEY (subscription_id, cursor)
) STRICT, WITHOUT ROWID;
-- What each was told about, so that only that is taken back.
CREATE TABLE told (
    subscription_id TEXT NOT NULL REFERENCES subscriptions(id) ON DELETE CASCADE,
    message INTEGER NOT NULL,
    at INTEGER NOT NULL,
    PRIMARY KEY (subscription_id, message)
) WITHOUT ROWID;
",
];

/// A signed-in device.
#[derive(Debug, Clone)]
pub struct Session {
    pub device_id: String,
    pub login: String,
}

pub struct Device {
    pub id: String,
    pub name: String,
    pub created_at: i64,
    pub last_seen: i64,
}

#[derive(Debug, Clone)]
pub struct NewDevice {
    pub id: String,
    pub login: String,
    /// Shown once; only its hash is kept.
    pub token: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The code is wrong, used or expired.
    Code,
    AlreadySetUp,
    DeviceLimit,
}

type Answer<T> = Result<std::result::Result<T, Refused>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeKind {
    Setup,
    Pair,
}

impl CodeKind {
    fn name(self) -> &'static str {
        match self {
            CodeKind::Setup => "setup",
            CodeKind::Pair => "pair",
        }
    }
}

pub struct Control(Mutex<Connection>);

impl Control {
    pub fn open(file: &Path, key: &[u8; 32]) -> Result<Control> {
        let mut conn = Connection::open(file).with_context(|| format!("can't open {}", file.display()))?;
        conn.pragma_update(None, "key", format!("x'{}'", crypto::hex(key)))?;
        // Plain SQLite ignores the key and would write everything readable.
        let cipher: Option<String> = conn.query_row("PRAGMA cipher_version", [], |row| row.get(0)).optional()?;
        ensure!(cipher.is_some_and(|version| !version.is_empty()), "this build can't encrypt its database");
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        conn.pragma_update(None, "journal_mode", "WAL").context("control.db doesn't open with this key")?;
        conn.pragma_update(None, "foreign_keys", true)?;
        // A revoked device or used code must not come back after a power cut.
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "secure_delete", true)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let version: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        let missing =
            MIGRATIONS.get(version as usize..).with_context(|| format!("control.db is from a newer version ({version})"))?;
        for migration in missing {
            tx.execute_batch(migration)?;
        }
        tx.pragma_update(None, "user_version", MIGRATIONS.len() as i64)?;
        tx.commit()?;
        Ok(Control(Mutex::new(conn)))
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn write<T>(&self, run: impl FnOnce(&Transaction) -> Result<T>) -> Result<T> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let value = run(&tx)?;
        tx.commit()?;
        Ok(value)
    }

    /// Bring everything into the main file, for a backup.
    pub fn settle(&self) -> Result<()> {
        Ok(self.conn().query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?)
    }

    /// Remember that this data came from a backup, until the engine knows.
    pub fn mark_restored(&self) -> Result<()> {
        self.write(|tx| {
            // Old news by now.
            tx.execute("DELETE FROM notices", [])?;
            set(tx, "restored", &true)
        })
    }

    pub fn is_restored(&self) -> Result<bool> {
        Ok(get(&self.conn(), "restored")?.unwrap_or(false))
    }

    pub fn clear_restored(&self) -> Result<()> {
        self.write(|tx| clear(tx, "restored"))
    }

    /// The key this server proves itself with, made once and kept for good.
    /// It comes back with a backup, like the server's name.
    pub fn signing_key(&self) -> Result<ring::signature::Ed25519KeyPair> {
        let seed: String = self.write(|tx| {
            if let Some(seed) = get(tx, "signing_key")? {
                return Ok(seed);
            }
            let seed = crypto::hex(&crypto::random::<32>());
            set(tx, "signing_key", &seed)?;
            Ok(seed)
        })?;
        let seed = crypto::unhex(&seed).context("the signing key is damaged")?;
        ring::signature::Ed25519KeyPair::from_seed_unchecked(&seed).map_err(|_| anyhow::anyhow!("the signing key is damaged"))
    }

    /// A random name for this server that it keeps for good.
    pub fn server_id(&self) -> Result<String> {
        self.write(|tx| match get(tx, "server_id")? {
            Some(id) => Ok(id),
            None => {
                let id = crypto::random_id();
                set(tx, "server_id", &id)?;
                Ok(id)
            }
        })
    }

    /// The certificate and its key (DER), made by `make` the first time.
    pub fn identity(&self, make: impl FnOnce() -> Result<(Vec<u8>, Vec<u8>)>) -> Result<(Vec<u8>, Vec<u8>)> {
        self.write(|tx| {
            if let (Some(certificate), Some(key)) = (get(tx, "certificate")?, get(tx, "certificate_key")?) {
                return Ok((certificate, key));
            }
            let (certificate, key) = make()?;
            set(tx, "certificate", &certificate)?;
            set(tx, "certificate_key", &key)?;
            Ok((certificate, key))
        })
    }

    /// The most disk the mailbox and uploads may take, in bytes, if limited.
    pub fn storage_limit(&self) -> Result<Option<u64>> {
        let megabytes: Option<i64> = get(&self.conn(), "storage_limit_mb")?;
        Ok(megabytes.map(|mb| (mb.max(0) as u64).saturating_mul(1024 * 1024)))
    }

    pub fn set_storage_limit(&self, megabytes: Option<i64>) -> Result<()> {
        self.write(|tx| match megabytes {
            Some(megabytes) => set(tx, "storage_limit_mb", &megabytes),
            None => clear(tx, "storage_limit_mb"),
        })
    }

    pub fn has_owner(&self) -> Result<bool> {
        Ok(self.conn().query_row("SELECT EXISTS (SELECT 1 FROM owner)", [], |row| row.get(0))?)
    }

    /// A code for a link. It replaces unused ones from the same place.
    pub fn create_code(&self, kind: CodeKind, device_id: Option<&str>, now: i64) -> Result<(String, i64)> {
        let code = crypto::random_secret();
        let ttl = match (kind, device_id) {
            (CodeKind::Setup, _) => SETUP_TTL,
            (CodeKind::Pair, Some(_)) => PAIRING_TTL,
            (CodeKind::Pair, None) => MACHINE_PAIRING_TTL,
        };
        self.write(|tx| {
            tx.execute("DELETE FROM codes WHERE device_id IS ?1 OR expires_at <= ?2", params![device_id, now])?;
            tx.execute(
                "INSERT INTO codes VALUES (?1, ?2, ?3, ?4)",
                params![crypto::hash(&code), kind.name(), device_id, now + ttl],
            )?;
            Ok(())
        })?;
        Ok((code, now + ttl))
    }

    /// Whether a setup code would work, to check before slow work.
    pub fn check_setup(&self, code: &str, now: i64) -> Answer<()> {
        if self.has_owner()? {
            return Ok(Err(Refused::AlreadySetUp));
        }
        let sql = "SELECT EXISTS (SELECT 1 FROM codes WHERE code_hash = ?1 AND kind = 'setup' AND expires_at > ?2)";
        let good: bool = self.conn().query_row(sql, params![crypto::hash(code), now], |row| row.get(0))?;
        Ok(if good { Ok(()) } else { Err(Refused::Code) })
    }

    /// Make the owner and sign in their first device. `recovery_key` can be
    /// read again until the owner confirms that they kept it.
    pub fn set_up(
        &self,
        code: &str,
        login: &str,
        password_hash: &str,
        recovery_key: &str,
        device: &str,
        now: i64,
    ) -> Answer<NewDevice> {
        self.write(|tx| {
            if tx.query_row("SELECT EXISTS (SELECT 1 FROM owner)", [], |row| row.get(0))? {
                return Ok(Err(Refused::AlreadySetUp));
            }
            if !use_code(tx, CodeKind::Setup, code, now)? {
                return Ok(Err(Refused::Code));
            }
            tx.execute("INSERT INTO owner VALUES (1, ?1, ?2)", [login, password_hash])?;
            set(tx, "recovery_key", &recovery_key)?;
            add_device(tx, device, now)
        })
    }

    /// The recovery key, until [`Self::confirm_recovery_key`].
    pub fn recovery_key(&self) -> Result<Option<String>> {
        get(&self.conn(), "recovery_key")
    }

    pub fn confirm_recovery_key(&self) -> Result<()> {
        self.write(|tx| clear(tx, "recovery_key"))
    }

    /// The owner's name and password hash.
    pub fn owner(&self) -> Result<Option<(String, String)>> {
        let sql = "SELECT login, password_hash FROM owner";
        Ok(self.conn().query_row(sql, [], |row| Ok((row.get(0)?, row.get(1)?))).optional()?)
    }

    /// Set a new password and sign out every device but `keep`. Returns the
    /// devices signed out.
    pub fn set_password(&self, password_hash: &str, keep: Option<&str>) -> Result<Vec<String>> {
        self.write(|tx| {
            tx.execute("UPDATE owner SET password_hash = ?1", [password_hash])?;
            // A link made with the old password must not add a device either.
            tx.execute("DELETE FROM codes WHERE kind = 'pair'", [])?;
            let mut statement = tx.prepare("DELETE FROM devices WHERE id IS NOT ?1 RETURNING id")?;
            let removed = statement.query_map([keep], |row| row.get(0))?;
            Ok(removed.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Sign a device in after its password was checked against `verified`. The
    /// hash is compared again, so a password changed meanwhile wins: `None`.
    pub fn sign_in(&self, verified: &str, device: &str, now: i64) -> Result<Option<std::result::Result<NewDevice, Refused>>> {
        self.write(|tx| {
            let sql = "SELECT EXISTS (SELECT 1 FROM owner WHERE password_hash = ?1)";
            if !tx.query_row(sql, [verified], |row| row.get(0))? {
                return Ok(None);
            }
            add_device(tx, device, now).map(Some)
        })
    }

    pub fn pair(&self, code: &str, device: &str, now: i64) -> Answer<NewDevice> {
        self.write(|tx| {
            if !use_code(tx, CodeKind::Pair, code, now)? {
                // Committed all the same: a late code is used up.
                return Ok(Err(Refused::Code));
            }
            add_device(tx, device, now)
        })
    }

    /// Whose token this is, or `None` when it is unknown, revoked or stale.
    pub fn session(&self, token: &str, now: i64) -> Result<Option<Session>> {
        let conn = self.conn();
        let found = conn
            .query_row(
                "SELECT devices.id, login, last_seen FROM devices, owner WHERE token_hash = ?1 AND last_seen > ?2",
                params![crypto::hash(token), now - DEVICE_IDLE],
                |row| Ok((Session { device_id: row.get(0)?, login: row.get(1)? }, row.get::<_, i64>(2)?)),
            )
            .optional()?;
        let Some((session, last_seen)) = found else { return Ok(None) };
        // Hourly is enough for the device list, and spares the disk.
        if now - last_seen > 60 * MINUTE {
            conn.execute("UPDATE devices SET last_seen = ?2 WHERE id = ?1", params![session.device_id, now])?;
        }
        Ok(Some(session))
    }

    /// Whether a device that was signed in still is.
    pub fn still_signed_in(&self, device_id: &str) -> Result<bool> {
        Ok(self.conn().query_row("SELECT EXISTS (SELECT 1 FROM devices WHERE id = ?1)", [device_id], |row| row.get(0))?)
    }

    pub fn devices(&self) -> Result<Vec<Device>> {
        let conn = self.conn();
        let mut statement = conn.prepare("SELECT id, name, created_at, last_seen FROM devices ORDER BY last_seen DESC, id")?;
        let rows = statement.query_map([], |row| {
            Ok(Device { id: row.get(0)?, name: row.get(1)?, created_at: row.get(2)?, last_seen: row.get(3)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Sign a device out. False when there is none.
    pub fn revoke_device(&self, device_id: &str) -> Result<bool> {
        self.write(|tx| Ok(tx.execute("DELETE FROM devices WHERE id = ?1", [device_id])? > 0))
    }

    /// Sign out every device and void every link. Returns the devices.
    pub fn revoke_all(&self) -> Result<Vec<String>> {
        self.write(|tx| {
            tx.execute("DELETE FROM codes WHERE kind = 'pair'", [])?;
            let mut statement = tx.prepare("DELETE FROM devices RETURNING id")?;
            let removed = statement.query_map([], |row| row.get(0))?;
            Ok(removed.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Where the server answers, for commands that run beside it: they may
    /// not have its settings.
    pub fn place(&self) -> Result<Option<crate::http::Place>> {
        let text: Option<String> = get(&self.conn(), "place")?;
        Ok(text.map(|text| serde_json::from_str(&text)).transpose()?)
    }

    pub fn set_place(&self, place: &crate::http::Place) -> Result<()> {
        let text = serde_json::to_string(place)?;
        self.write(|tx| set(tx, "place", &text))
    }

    pub fn put_credential(&self, name: &str, secret: &str) -> Result<()> {
        self.write(|tx| {
            let sql = "INSERT INTO credentials VALUES (?1, ?2) ON CONFLICT DO UPDATE SET secret = excluded.secret";
            tx.execute(sql, [name, secret])?;
            Ok(())
        })
    }

    pub fn credential(&self, name: &str) -> Result<Option<String>> {
        Ok(self.conn().query_row("SELECT secret FROM credentials WHERE name = ?1", [name], |row| row.get(0)).optional()?)
    }

    pub fn delete_credential(&self, name: &str) -> Result<()> {
        self.write(|tx| {
            tx.execute("DELETE FROM credentials WHERE name = ?1", [name])?;
            Ok(())
        })
    }
}

fn get<T: rusqlite::types::FromSql>(conn: &Connection, name: &str) -> Result<Option<T>> {
    Ok(conn.query_row("SELECT value FROM meta WHERE name = ?1", [name], |row| row.get(0)).optional()?)
}

fn set(conn: &Connection, name: &str, value: &dyn rusqlite::ToSql) -> Result<()> {
    conn.execute("INSERT INTO meta VALUES (?1, ?2) ON CONFLICT DO UPDATE SET value = excluded.value", params![name, value])?;
    Ok(())
}

fn clear(conn: &Connection, name: &str) -> Result<()> {
    conn.execute("DELETE FROM meta WHERE name = ?1", [name])?;
    Ok(())
}

fn use_code(tx: &Transaction, kind: CodeKind, code: &str, now: i64) -> Result<bool> {
    let sql = "DELETE FROM codes WHERE code_hash = ?1 AND kind = ?2 RETURNING expires_at";
    let expires: Option<i64> = tx.query_row(sql, params![crypto::hash(code), kind.name()], |row| row.get(0)).optional()?;
    Ok(expires.is_some_and(|expires| expires > now))
}

fn add_device(tx: &Transaction, name: &str, now: i64) -> Answer<NewDevice> {
    // Devices signed out by disuse don't count.
    tx.execute("DELETE FROM devices WHERE last_seen <= ?1", [now - DEVICE_IDLE])?;
    if tx.query_row("SELECT count(*) FROM devices", [], |row| row.get::<_, i64>(0))? >= MOST_DEVICES {
        return Ok(Err(Refused::DeviceLimit));
    }
    let login = tx.query_row("SELECT login FROM owner", [], |row| row.get(0))?;
    let device = NewDevice { id: crypto::random_id(), login, token: crypto::random_secret() };
    tx.execute("INSERT INTO devices VALUES (?1, ?2, ?3, ?4, ?4)", params![device.id, name, crypto::hash(&device.token), now])?;
    Ok(Ok(device))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn open() -> (tempfile::TempDir, Control) {
        let dir = tempfile::tempdir().unwrap();
        let control = Control::open(&dir.path().join(FILE), &[7; 32]).unwrap();
        (dir, control)
    }

    fn setup() -> (tempfile::TempDir, Control, NewDevice) {
        let (dir, control) = open();
        let (code, _) = control.create_code(CodeKind::Setup, None, 0).unwrap();
        let device = control.set_up(&code, "ann", "h", "recovery", "Laptop", 0).unwrap().unwrap();
        (dir, control, device)
    }

    #[test]
    fn there_is_one_owner_and_setup_codes_expire() {
        let (_dir, control) = open();
        let set_up = |code: &str, now| control.set_up(code, "ann", "h", "r", "Laptop", now).unwrap().map(|_| ()).unwrap_err();
        let (late, _) = control.create_code(CodeKind::Setup, None, 0).unwrap();
        assert_eq!(control.check_setup(&late, SETUP_TTL).unwrap(), Err(Refused::Code));
        assert_eq!(set_up(&late, SETUP_TTL), Refused::Code);
        let (old, _) = control.create_code(CodeKind::Setup, None, 0).unwrap();
        let (code, _) = control.create_code(CodeKind::Setup, None, 0).unwrap();
        assert_eq!(set_up(&old, 1), Refused::Code);
        assert_eq!(control.pair(&code, "Phone", 1).unwrap().unwrap_err(), Refused::Code);
        assert!(control.set_up(&code, "ann", "h", "r", "Laptop", 1).unwrap().is_ok());
        assert_eq!(set_up(&code, 1), Refused::AlreadySetUp);
        assert_eq!(control.check_setup(&code, 1).unwrap(), Err(Refused::AlreadySetUp));
    }

    #[test]
    fn pairing_codes_expire_and_work_once() {
        let (_dir, control, laptop) = setup();
        let code = || control.create_code(CodeKind::Pair, Some(&laptop.id), 1000).unwrap().0;
        let late = code();
        assert_eq!(control.pair(&late, "Phone", 1000 + PAIRING_TTL).unwrap().unwrap_err(), Refused::Code);
        // Trying it late used it up.
        assert!(control.pair(&late, "Phone", 1000).unwrap().is_err());

        let good = code();
        let phone = control.pair(&good, "Phone", 999 + PAIRING_TTL).unwrap().unwrap();
        assert_eq!(control.session(&phone.token, 2000).unwrap().unwrap().login, "ann");
        assert!(control.pair(&good, "Phone", 1001).unwrap().is_err());

        // A newer code, a revoked device and a new password void older ones.
        let (first, second) = (code(), code());
        assert!(control.pair(&first, "Phone", 1001).unwrap().is_err());
        assert!(control.revoke_device(&laptop.id).unwrap());
        assert!(control.pair(&second, "Phone", 1001).unwrap().is_err());
        let (third, _) = control.create_code(CodeKind::Pair, None, 1000).unwrap();
        control.set_password("h2", None).unwrap();
        assert!(control.pair(&third, "Phone", 1001).unwrap().is_err());
    }

    #[test]
    fn tokens_stop_after_long_disuse() {
        let (_dir, control, device) = setup();
        assert!(control.session(&device.token, DEVICE_IDLE - 1).unwrap().is_some());
        // That use renewed it.
        assert!(control.session(&device.token, DEVICE_IDLE + DAY).unwrap().is_some());
        assert!(control.session(&device.token, 3 * DEVICE_IDLE).unwrap().is_none());
    }

    #[test]
    fn a_changed_password_beats_a_sign_in_under_way() {
        let (_dir, control, device) = setup();
        for _ in 1..MOST_DEVICES {
            control.sign_in("h", "Phone", 1).unwrap().unwrap().unwrap();
        }
        assert_eq!(control.sign_in("h", "Phone", 1).unwrap().unwrap().unwrap_err(), Refused::DeviceLimit);
        assert_eq!(control.set_password("h2", Some(&device.id)).unwrap().len() as i64, MOST_DEVICES - 1);
        assert!(control.sign_in("h", "Phone", 1).unwrap().is_none());
    }

    #[test]
    fn nothing_in_the_file_is_readable() {
        let (dir, control, device) = setup();
        control.put_credential("1:password", "correct horse").unwrap();
        control.identity(|| Ok((b"certificate".to_vec(), b"private part".to_vec()))).unwrap();
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let bytes = std::fs::read(entry.unwrap().path()).unwrap();
            for secret in ["correct horse", "private part", "recovery", "Laptop", &device.token, "CREATE TABLE", "SQLite format"]
            {
                assert!(!bytes.windows(secret.len()).any(|window| window == secret.as_bytes()), "{secret}");
            }
        }
        assert_eq!(control.credential("1:password").unwrap().unwrap(), "correct horse");
        drop(control);
        assert!(Control::open(&dir.path().join(FILE), &[8; 32]).is_err());
        assert!(Control::open(&dir.path().join(FILE), &[7; 32]).unwrap().has_owner().unwrap());
    }
}
