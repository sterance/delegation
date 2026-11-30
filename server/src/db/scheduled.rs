//! Scheduled backups: the same `VACUUM INTO` copy as
//! `delegation-server backup`, taken by the server itself every
//! `DB_BACKUP_INTERVAL_HOURS`, so a host needs no cron job for it.
//!
//! Each backup is written under a temporary name and renamed when complete,
//! so the directory only ever holds whole backups for an off-site job to
//! pick up. Only files named `delegation-scheduled-<UTC time>.db` are
//! counted and pruned: manual and pre-migration backups are never touched.

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const PREFIX: &str = "delegation-scheduled-";
const SUFFIX: &str = ".db";
/// Appended while a backup is being written.
const PARTIAL: &str = ".partial";

pub struct Written {
    pub path: PathBuf,
    pub bytes: u64,
    /// Older scheduled backups deleted to stay within `keep`.
    pub deleted: Vec<PathBuf>,
}

/// Writes one backup of the database at `db_path` into `dir`, named after
/// `now`, then deletes the oldest scheduled backups beyond `keep`.
pub fn write(db_path: &str, dir: &Path, keep: usize, now: SystemTime) -> Result<Written> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    // Left over if the server stopped mid-backup.
    for entry in std::fs::read_dir(dir)?.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(PREFIX) && name.ends_with(PARTIAL) {
            let _ = std::fs::remove_file(entry.path());
        }
    }

    // Fixed width, so name order is time order: 20261108T101500.123Z.
    let stamp = protocol::utc_timestamp(now, true).replace(['-', ':'], "");
    let path = dir.join(format!("{PREFIX}{stamp}{SUFFIX}"));
    let partial = dir.join(format!("{PREFIX}{stamp}{SUFFIX}{PARTIAL}"));

    // A connection of its own, read-only, rather than the server's: in WAL
    // mode it reads a snapshot without holding up the server's writes, and
    // the server's queries don't wait for the copy.
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening {db_path} for a backup"))?;
    conn.busy_timeout(super::BUSY_TIMEOUT)?;
    let partial_str = partial.to_string_lossy().into_owned();
    if let Err(e) = super::backup(&conn, &partial_str) {
        let _ = std::fs::remove_file(&partial);
        return Err(e);
    }
    drop(conn);
    std::fs::rename(&partial, &path).with_context(|| format!("renaming the backup to {}", path.display()))?;
    let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let deleted = prune(dir, keep);
    Ok(Written { path, bytes, deleted })
}

/// Scheduled backups in `dir`, oldest first.
fn list(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            (name.starts_with(PREFIX) && name.ends_with(SUFFIX)).then(|| (name, e.path()))
        })
        .collect();
    found.sort();
    found.into_iter().map(|(_, path)| path).collect()
}

/// Deletes all but the newest `keep` scheduled backups, by name.
fn prune(dir: &Path, keep: usize) -> Vec<PathBuf> {
    let mut deleted = Vec::new();
    for old in list(dir).iter().rev().skip(keep.max(1)) {
        match std::fs::remove_file(old) {
            Ok(()) => deleted.push(old.clone()),
            Err(e) => crate::log(format!("[db] couldn't delete old backup {}: {e}", old.display())),
        }
    }
    deleted
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("delegation-scheduled-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn keeps_the_newest_and_leaves_other_backups_alone() {
        let dir = temp_dir("prune");
        let db_path = dir.join("delegation.db").to_string_lossy().into_owned();
        let db = super::super::open(&db_path, 3).unwrap();
        db.blocking(|c| Ok(c.execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES (42);")?))
            .unwrap();
        let backups = dir.join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        // Not ours: a manual backup, a pre-migration one, and a partial
        // scheduled one from a server that stopped mid-backup.
        for other in [
            "delegation-backup-2026-11-01T000000Z.db",
            "delegation.db.pre-v2-20261108T101500.123Z.bak",
            "delegation-scheduled-20261101T000000.000Z.db.partial",
        ] {
            std::fs::write(backups.join(other), "x").unwrap();
        }

        let day = Duration::from_secs(86_400);
        let start = UNIX_EPOCH + Duration::from_secs(1_795_000_000);
        for n in 0..4 {
            let written = write(&db_path, &backups, 2, start + day * n).unwrap();
            assert!(written.bytes > 0);
            assert_eq!(written.deleted.len(), if n < 2 { 0 } else { 1 });
        }
        let stamp = |n: u32| protocol::utc_timestamp(start + day * n, true).replace(['-', ':'], "");
        assert_eq!(
            names(&backups),
            vec![
                "delegation-backup-2026-11-01T000000Z.db".to_string(),
                format!("delegation-scheduled-{}.db", stamp(2)),
                format!("delegation-scheduled-{}.db", stamp(3)),
                "delegation.db.pre-v2-20261108T101500.123Z.bak".to_string(),
            ],
            "the two newest scheduled backups, the others untouched, the partial one gone"
        );

        // Each is a whole database.
        let copy = Connection::open(backups.join(format!("delegation-scheduled-{}.db", stamp(3)))).unwrap();
        let x: i64 = copy.query_row("SELECT x FROM t", [], |r| r.get(0)).unwrap();
        assert_eq!(x, 42);
        let check: String = copy.query_row("PRAGMA integrity_check", [], |r| r.get(0)).unwrap();
        assert_eq!(check, "ok");
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_backup_leaves_nothing_behind() {
        let dir = temp_dir("fails");
        let missing = dir.join("no-such.db").to_string_lossy().into_owned();
        assert!(write(&missing, &dir.join("backups"), 7, SystemTime::now()).is_err());
        assert!(names(&dir.join("backups")).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
