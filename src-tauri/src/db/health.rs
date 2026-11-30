//! Detects a database the app can no longer use (audit C2, 2026-11-27).
//!
//! Most writes are best-effort per row, so a database that has gone away (its
//! files revoked by the OS, the disk failing) used to surface only as a stream
//! of per-row warnings while the scan reported success and saved nothing. These
//! helpers let a long-running job tell "this row failed" apart from "storage is
//! gone", try once to recover, and otherwise stop loudly.

use anyhow::{anyhow, Result};
use deadpool_sqlite::Pool;
use rusqlite::ErrorCode;

/// Error texts SQLite produces for storage-level failures, for errors that
/// reach a caller only as strings.
///
/// "out of memory" is included because SQLCipher reports a page that fails
/// decryption or authentication as `SQLITE_NOMEM`.
const FATAL_TEXTS: [&str; 5] = [
    "disk I/O error",
    "database disk image is malformed",
    "file is not a database",
    "unable to open database file",
    "out of memory",
];

/// Whether an error means the database itself is unusable, not one bad row.
pub fn is_fatal(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| match cause.downcast_ref::<rusqlite::Error>() {
            Some(rusqlite::Error::SqliteFailure(e, _)) => matches!(
                e.code,
                ErrorCode::SystemIoFailure
                    | ErrorCode::DatabaseCorrupt
                    | ErrorCode::NotADatabase
                    | ErrorCode::CannotOpen
                    | ErrorCode::OutOfMemory
            ),
            _ => is_fatal_text(&cause.to_string()),
        })
}

/// [`is_fatal`] for an error that is only available as text.
pub fn is_fatal_text(msg: &str) -> bool {
    FATAL_TEXTS.iter().any(|t| msg.contains(t))
}

/// Reads the schema in a fresh transaction, which needs the database files.
pub async fn probe(pool: &Pool) -> Result<()> {
    let conn = pool
        .get()
        .await
        .map_err(|e| anyhow!("no database connection: {e}"))?;
    conn.interact(|c| {
        c.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
            r.get::<_, i64>(0)
        })
    })
    .await
    .map_err(|e| anyhow!("database probe did not run: {e}"))??;
    Ok(())
}

/// Probes the database and, if that fails, drops every idle connection so the
/// next one is opened fresh, then probes once more.
pub async fn recover(pool: &Pool) -> Result<()> {
    if probe(pool).await.is_ok() {
        return Ok(());
    }
    pool.retain(|_, _| false);
    probe(pool).await
}

/// What the user is told when a scan stops because storage is gone.
pub const STORAGE_LOST_MESSAGE: &str = "Dinero lost access to its database, so the scan stopped. \
Nothing after this point was saved. Restart Dinero and run the scan again.";

#[cfg(test)]
mod tests {
    use super::*;

    fn sqlite_err(code: i32) -> anyhow::Error {
        anyhow::Error::new(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(code),
            None,
        ))
    }

    #[test]
    fn storage_failures_are_fatal_but_row_failures_are_not() {
        for code in [
            rusqlite::ffi::SQLITE_IOERR,
            rusqlite::ffi::SQLITE_CORRUPT,
            rusqlite::ffi::SQLITE_NOTADB,
            rusqlite::ffi::SQLITE_CANTOPEN,
            rusqlite::ffi::SQLITE_NOMEM,
        ] {
            assert!(is_fatal(&sqlite_err(code)), "code {code} should be fatal");
        }
        for code in [rusqlite::ffi::SQLITE_CONSTRAINT, rusqlite::ffi::SQLITE_BUSY] {
            assert!(
                !is_fatal(&sqlite_err(code)),
                "code {code} is a row/lock problem"
            );
        }
        // Errors that arrive wrapped in context or only as text.
        assert!(is_fatal(
            &sqlite_err(rusqlite::ffi::SQLITE_CORRUPT).context("could not persist")
        ));
        assert!(is_fatal_text(
            "could not persist transaction: database disk image is malformed"
        ));
        assert!(!is_fatal_text("UNIQUE constraint failed: transactions.id"));
    }

    #[tokio::test]
    async fn healthy_database_probes_and_recovers() {
        let dir = std::env::temp_dir().join(format!("dinero_health_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::db::init_db(dir.join("finance.db")).await.unwrap();
        probe(&pool).await.unwrap();
        recover(&pool).await.unwrap();
        pool.close();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
