use anyhow::{Context, Result, ensure};
use rusqlite::Connection;
use std::path::Path;
use std::time::Duration;

/// Keeps a database's main file as it is while others go on writing: what they
/// write stays in the write-ahead log until this is dropped.
///
/// How: with writers held back for a moment, the log is moved into the main
/// file. A reader that starts then needs only that file, and SQLite never
/// changes a page of it while such a reader exists.
pub struct Frozen(Connection);

const PATIENCE: Duration = Duration::from_secs(10);
const TRIES: u32 = 100;

impl Frozen {
    pub fn new(file: &Path, key: Option<&[u8; 32]>) -> Result<Frozen> {
        let (writer, mover) = (open(file, key)?, open(file, key)?);
        for _ in 0..TRIES {
            writer.execute_batch("BEGIN IMMEDIATE").context("the database is busy")?;
            let (refused, all, moved): (bool, i64, i64) =
                mover.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
            // Refused while another connection moves the log itself; it says -1
            // for both numbers then. Less is moved than there is when somebody
            // still reads an older state.
            let reader = (!refused && all >= 0 && all == moved).then(|| -> Result<Connection> {
                let reader = open(file, key)?;
                reader.execute_batch("BEGIN")?;
                touch(&reader)?;
                Ok(reader)
            });
            writer.execute_batch("ROLLBACK")?;
            if let Some(reader) = reader {
                return Ok(Frozen(reader?));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        anyhow::bail!("something keeps reading the database, so it can't be copied")
    }

    /// The view held to the end.
    pub fn check(&self) -> Result<()> {
        ensure!(!self.0.is_autocommit(), "the database was let go too early");
        touch(&self.0)
    }
}

fn touch(conn: &Connection) -> Result<()> {
    Ok(conn.query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))?)
}

fn open(file: &Path, key: Option<&[u8; 32]>) -> Result<Connection> {
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(file, flags).with_context(|| format!("can't open {}", file.display()))?;
    if let Some(key) = key {
        let hex: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
        conn.pragma_update(None, "key", format!("x'{hex}'"))?;
    }
    conn.busy_timeout(PATIENCE)?;
    let mode: String =
        conn.query_row("PRAGMA journal_mode", [], |row| row.get(0)).context("the database doesn't open with its key")?;
    ensure!(mode == "wal", "the database doesn't use a write-ahead log");
    Ok(conn)
}
