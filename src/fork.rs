//! What Fuda adds to Kanzo's database, kept apart so the fork stays easy to rebase.
//!
//! Fork migrations have their own track, `fork_version` in `meta`, next to Kanzo's
//! `schema_version`, which they never touch: a board used by Fuda still opens in Kanzo,
//! which ignores the extra tables. Every fork table and trigger starts with `fuda_`, so a
//! future Kanzo migration can't create one with the same name.
//!
//! A child module of `store` (see the `#[path]` there), so it reaches the store's private
//! connection and `write` without changing a line of Kanzo's code.

use super::{Error, Result};
use rusqlite::{Connection, OptionalExtension};

/// Append-only, like `MIGRATIONS`: never edit one after release.
pub const FORK_MIGRATIONS: &[&str] = &[
    // Where to POST the board's events. Follows the board in `fuda sync` and `fuda share`,
    // like the rest of the database; only `webhooks_sender` (meta) sends them.
    "CREATE TABLE fuda_webhooks (
         id         INTEGER PRIMARY KEY AUTOINCREMENT,
         url        TEXT NOT NULL,
         secret     TEXT NOT NULL DEFAULT '',
         -- Comma-separated event kinds; '' is all of them.
         kinds      TEXT NOT NULL DEFAULT '',
         -- NULL is every project.
         project_id INTEGER REFERENCES projects(id) ON DELETE CASCADE,
         -- Only moves and changes into this column; NULL is any.
         status_to  TEXT,
         enabled    INTEGER NOT NULL DEFAULT 1,
         created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
     );
     CREATE TRIGGER fuda_webhooks_insert AFTER INSERT ON fuda_webhooks BEGIN UPDATE meta SET value = value + 1 WHERE key = 'changes'; END;
     CREATE TRIGGER fuda_webhooks_update AFTER UPDATE ON fuda_webhooks BEGIN UPDATE meta SET value = value + 1 WHERE key = 'changes'; END;
     CREATE TRIGGER fuda_webhooks_delete AFTER DELETE ON fuda_webhooks BEGIN UPDATE meta SET value = value + 1 WHERE key = 'changes'; END;",
];

fn fork_version(c: &Connection) -> rusqlite::Result<Option<usize>> {
    Ok(c.query_row("SELECT value FROM meta WHERE key = 'fork_version'", [], |r| r.get::<_, String>(0))
        .optional()?
        .and_then(|v| v.parse().ok()))
}

/// For `migrate`'s fast path. False before the first migration, when there is no meta table.
pub(super) fn up_to_date(c: &Connection) -> bool {
    fork_version(c).ok().flatten() == Some(FORK_MIGRATIONS.len())
}

/// Runs in `migrate`'s write, after Kanzo's migrations; writes nothing when up to date.
pub(super) fn migrate(c: &Connection) -> Result<()> {
    let version = fork_version(c)?.unwrap_or(0);
    let latest = FORK_MIGRATIONS.len();
    if version > latest {
        return Err(Error::Invalid("this board was saved by a newer version of Fuda; rebuild Fuda from source".into()));
    }
    if version == latest {
        return Ok(());
    }
    for sql in &FORK_MIGRATIONS[version..] {
        c.execute_batch(sql)?;
    }
    c.execute(
        "INSERT INTO meta (key, value) VALUES ('fork_version', ?1) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [latest.to_string()],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::MIGRATIONS;
    use super::super::Store;
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("kanzo.db"), None).unwrap();
        store.migrate().unwrap();
        (dir, store)
    }

    fn meta(s: &Store, key: &str) -> Option<String> {
        s.conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0)).optional().unwrap()
    }

    #[test]
    fn a_new_board_gets_the_fork_migrations_and_kanzo_keeps_its_version() {
        let (_dir, s) = store();
        assert_eq!(meta(&s, "fork_version"), Some(FORK_MIGRATIONS.len().to_string()));
        assert_eq!(meta(&s, "schema_version"), Some(MIGRATIONS.len().to_string()));
        s.conn.execute_batch("SELECT 1 FROM fuda_webhooks").unwrap();
    }

    #[test]
    fn migrate_writes_nothing_when_up_to_date() {
        let (dir, s) = store();
        // Another writer holds the lock: a migrate that began a write would fail at once.
        let other = Connection::open(dir.path().join("kanzo.db")).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        s.conn.busy_timeout(std::time::Duration::ZERO).unwrap();
        s.migrate().unwrap();
    }

    #[test]
    fn a_board_from_kanzo_gains_the_fork_tables_and_keeps_its_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kanzo.db");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)").unwrap();
            for sql in MIGRATIONS {
                c.execute_batch(sql).unwrap();
            }
            c.execute(
                "INSERT INTO meta VALUES ('schema_version', ?1), ('compatible', ?2)",
                [MIGRATIONS.len().to_string(), super::super::COMPATIBLE_FROM.to_string()],
            )
            .unwrap();
            c.execute_batch(
                "INSERT INTO projects (slug, name) VALUES ('api', 'api');
                 INSERT INTO tasks (project_id, title, status, position) VALUES (1, 'kept', 'todo', 1);",
            )
            .unwrap();
        }
        let s = Store::open(&path, None).unwrap();
        s.migrate().unwrap();
        assert_eq!(meta(&s, "fork_version"), Some(FORK_MIGRATIONS.len().to_string()));
        assert_eq!(meta(&s, "schema_version"), Some(MIGRATIONS.len().to_string()));
        assert_eq!(s.find_task("api#1").unwrap().title, "kept");
        s.conn.execute_batch("SELECT 1 FROM fuda_webhooks").unwrap();
    }

    #[test]
    fn a_board_from_a_newer_compatible_kanzo_still_gets_the_fork_tables() {
        let (_dir, s) = store();
        s.conn
            .execute_batch(&format!(
                "DROP TABLE fuda_webhooks; DELETE FROM meta WHERE key = 'fork_version';
                 UPDATE meta SET value = '{}' WHERE key = 'schema_version';",
                MIGRATIONS.len() + 1
            ))
            .unwrap();
        s.migrate().unwrap();
        assert_eq!(meta(&s, "fork_version"), Some(FORK_MIGRATIONS.len().to_string()));
        assert_eq!(meta(&s, "schema_version"), Some((MIGRATIONS.len() + 1).to_string()));
        s.conn.execute_batch("SELECT 1 FROM fuda_webhooks").unwrap();
    }

    #[test]
    fn a_board_from_a_newer_fuda_is_refused() {
        let (_dir, s) = store();
        let newer = FORK_MIGRATIONS.len() + 1;
        s.conn.execute("UPDATE meta SET value = ?1 WHERE key = 'fork_version'", [newer.to_string()]).unwrap();
        assert!(s.migrate().unwrap_err().to_string().contains("newer version of Fuda"));
        assert_eq!(meta(&s, "fork_version"), Some(newer.to_string()));
    }
}
