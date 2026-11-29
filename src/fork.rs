//! What Fuda adds to Kanzo's database, kept apart so the fork stays easy to rebase.
//!
//! Fork migrations have their own track, `fork_version` in `meta`, next to Kanzo's
//! `schema_version`, which they never touch: a board used by Fuda still opens in Kanzo,
//! which ignores the extra tables. Every fork table and trigger starts with `fuda_`, so a
//! future Kanzo migration can't create one with the same name.
//!
//! A child module of `store` (see the `#[path]` there), so it reaches the store's private
//! connection and `write` without changing a line of Kanzo's code.

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;

use super::{Error, Result, Store};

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

/// What `/api/events` calls `kind`, as the events triggers in `MIGRATIONS` write it.
pub const EVENT_KINDS: [&str; 5] = ["task.created", "task.moved", "task.updated", "task.deleted", "comment.added"];

#[derive(Debug, Clone, Serialize)]
pub struct Webhook {
    pub id: i64,
    pub url: String,
    /// Signs the body; never sent back to the board.
    #[serde(skip)]
    pub secret: String,
    pub has_secret: bool,
    /// Empty is every kind.
    pub kinds: Vec<String>,
    /// The project's slug; none is every project.
    pub project: Option<String>,
    pub project_id: Option<i64>,
    pub status_to: Option<String>,
    pub enabled: bool,
    pub created_at: String,
}

/// An event as webhooks read it: what `Event` says, with the plain ids and the nonce.
#[derive(Debug, Clone)]
pub struct HookEvent {
    pub id: i64,
    /// Tells this event apart from one with the same id in another copy of the board.
    pub nonce: i64,
    pub at: String,
    pub kind: String,
    pub task_id: i64,
    pub project_id: i64,
    /// The project's slug when the event was written.
    pub project: String,
    pub status_from: Option<String>,
    pub status_to: Option<String>,
    pub author: Option<String>,
}

/// For `add_webhook`, which needs `url`, and `update_webhook`, which changes what is set.
/// An empty `kinds`, `project` or `status_to` clears the filter.
#[derive(Debug, Default)]
pub struct WebhookPatch {
    pub url: Option<String>,
    pub secret: Option<String>,
    /// Comma-separated, from `EVENT_KINDS`.
    pub kinds: Option<String>,
    /// A project's slug.
    pub project: Option<String>,
    pub status_to: Option<String>,
    pub enabled: Option<bool>,
}

/// Curl gets the URL as an argument: it must not read as an option, nor hold anything
/// that isn't a URL. (Delivery should still pass `--globoff`, for `[]` and `{}`.)
fn clean_url(url: &str) -> Result<String> {
    let url = url.trim();
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"));
    if rest.is_none_or(str::is_empty) || url.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err(Error::Invalid(format!("not a web address: {url:?}; use http://… or https://…")));
    }
    if url.len() > 2048 {
        return Err(Error::Invalid("the web address is longer than 2048 bytes".into()));
    }
    Ok(url.to_string())
}

fn clean_kinds(kinds: &str) -> Result<String> {
    let mut clean: Vec<&str> = Vec::new();
    for kind in kinds.split(',').map(str::trim).filter(|k| !k.is_empty()) {
        if !EVENT_KINDS.contains(&kind) {
            return Err(Error::Invalid(format!("unknown event {kind:?}; use some of: {}", EVENT_KINDS.join(", "))));
        }
        if !clean.contains(&kind) {
            clean.push(kind);
        }
    }
    Ok(clean.join(","))
}

/// What a patch sets, checked before the write; `None` leaves a column as it is.
struct Checked {
    url: Option<String>,
    kinds: Option<String>,
    project_id: Option<Option<i64>>,
    status_to: Option<Option<String>>,
}

impl Store {
    const WEBHOOK_SELECT: &str =
        "SELECT w.id, w.url, w.secret, w.kinds, p.slug, w.project_id, w.status_to, w.enabled, w.created_at
         FROM fuda_webhooks w LEFT JOIN projects p ON p.id = w.project_id";

    fn webhook_row(r: &Row) -> rusqlite::Result<Webhook> {
        let secret: String = r.get(2)?;
        let kinds: String = r.get(3)?;
        Ok(Webhook {
            id: r.get(0)?,
            url: r.get(1)?,
            has_secret: !secret.is_empty(),
            secret,
            kinds: kinds.split(',').filter(|k| !k.is_empty()).map(String::from).collect(),
            project: r.get(4)?,
            project_id: r.get(5)?,
            status_to: r.get(6)?,
            enabled: r.get(7)?,
            created_at: r.get(8)?,
        })
    }

    pub fn webhooks(&self) -> Result<Vec<Webhook>> {
        let mut stmt = self.conn.prepare_cached(&format!("{} ORDER BY w.id", Self::WEBHOOK_SELECT))?;
        let rows = stmt.query_map([], Self::webhook_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn webhook(&self, id: i64) -> Result<Webhook> {
        let sql = format!("{} WHERE w.id = ?1", Self::WEBHOOK_SELECT);
        self.conn
            .query_row(&sql, [id], Self::webhook_row)
            .optional()?
            .ok_or_else(|| Error::NotFound(format!("no webhook {id}")))
    }

    fn check_webhook(&self, patch: &WebhookPatch) -> Result<Checked> {
        let project_id = match patch.project.as_deref().map(str::trim) {
            None => None,
            Some("") => Some(None),
            Some(slug) => match self.project_by_slug(slug)? {
                Some(p) => Some(Some(p.id)),
                None => return Err(Error::NotFound(format!("no project {slug:?}"))),
            },
        };
        let status_to = match patch.status_to.as_deref().map(str::trim) {
            None => None,
            Some("") => Some(None),
            Some(status) => {
                self.check_status(status)?;
                Some(Some(status.to_string()))
            }
        };
        Ok(Checked {
            url: patch.url.as_deref().map(clean_url).transpose()?,
            kinds: patch.kinds.as_deref().map(clean_kinds).transpose()?,
            project_id,
            status_to,
        })
    }

    /// The first webhook makes `sender`, this computer's name, the one that sends them,
    /// unless one already does.
    pub fn add_webhook(&self, patch: WebhookPatch, sender: &str) -> Result<Webhook> {
        let checked = self.check_webhook(&patch)?;
        let url = checked.url.ok_or_else(|| Error::Invalid("a webhook needs a web address".into()))?;
        let id = self.write(|c| {
            c.execute(
                "INSERT INTO fuda_webhooks (url, secret, kinds, project_id, status_to, enabled) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    url,
                    patch.secret.as_deref().unwrap_or(""),
                    checked.kinds.as_deref().unwrap_or(""),
                    checked.project_id.flatten(),
                    checked.status_to.flatten(),
                    patch.enabled.unwrap_or(true),
                ],
            )?;
            let id = c.last_insert_rowid();
            c.execute("INSERT OR IGNORE INTO meta (key, value) VALUES ('webhooks_sender', ?1)", [sender.trim()])?;
            Ok(id)
        })?;
        self.webhook(id)
    }

    pub fn update_webhook(&self, id: i64, patch: WebhookPatch) -> Result<Webhook> {
        let checked = self.check_webhook(&patch)?;
        self.write(|c| {
            // Each column keeps its value where the patch leaves it out.
            let changed = c.execute(
                "UPDATE fuda_webhooks SET
                     url        = coalesce(?2, url),
                     secret     = coalesce(?3, secret),
                     kinds      = coalesce(?4, kinds),
                     project_id = CASE WHEN ?5 THEN ?6 ELSE project_id END,
                     status_to  = CASE WHEN ?7 THEN ?8 ELSE status_to END,
                     enabled    = coalesce(?9, enabled)
                 WHERE id = ?1",
                params![
                    id,
                    checked.url,
                    patch.secret,
                    checked.kinds,
                    checked.project_id.is_some(),
                    checked.project_id.flatten(),
                    checked.status_to.is_some(),
                    checked.status_to.flatten(),
                    patch.enabled,
                ],
            )?;
            if changed == 0 {
                return Err(Error::NotFound(format!("no webhook {id}")));
            }
            Ok(())
        })?;
        self.webhook(id)
    }

    pub fn delete_webhook(&self, id: i64) -> Result<()> {
        self.write(|c| {
            if c.execute("DELETE FROM fuda_webhooks WHERE id = ?1", [id])? == 0 {
                return Err(Error::NotFound(format!("no webhook {id}")));
            }
            Ok(())
        })
    }

    /// The events after the id `after`, oldest first, at most `limit`.
    pub fn hook_events(&self, after: i64, limit: usize) -> Result<Vec<HookEvent>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, nonce, at, kind, task_id, project_id, project, status_from, status_to, author
             FROM events WHERE id > ?1 ORDER BY id LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![after, limit as i64], |r| {
            Ok(HookEvent {
                id: r.get(0)?,
                nonce: r.get(1)?,
                at: r.get(2)?,
                kind: r.get(3)?,
                task_id: r.get(4)?,
                project_id: r.get(5)?,
                project: r.get(6)?,
                status_from: r.get(7)?,
                status_to: r.get(8)?,
                author: r.get(9)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The oldest kept event's id, and the newest one's id and nonce; all 0 when there is none.
    pub fn event_ends(&self) -> Result<(i64, i64, i64)> {
        Ok(self.conn.query_row(
            "SELECT coalesce(min(id), 0), coalesce(max(id), 0),
                    coalesce((SELECT nonce FROM events ORDER BY id DESC LIMIT 1), 0) FROM events",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?)
    }

    /// The id of the newest kept event from before `at`, 0 when there is none. Never looks
    /// back more than a minute: a sender that lost its cursor, as after a reinstall, must not
    /// send a whole history again.
    pub fn last_event_before(&self, at: &str) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT coalesce(max(id), 0) FROM events
             WHERE at < max(?1, strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-60 seconds'))",
            [at],
            |r| r.get(0),
        )?)
    }

    /// The nonce of the event `id`, if it is still kept.
    pub fn event_nonce(&self, id: i64) -> Result<Option<i64>> {
        Ok(self.conn.query_row("SELECT nonce FROM events WHERE id = ?1", [id], |r| r.get(0)).optional()?)
    }

    /// The one computer that sends this board's webhooks, so two synced copies of the
    /// board don't send each event twice.
    pub fn webhooks_sender(&self) -> Result<Option<String>> {
        Ok(self.conn.query_row("SELECT value FROM meta WHERE key = 'webhooks_sender'", [], |r| r.get(0)).optional()?)
    }

    pub fn set_webhooks_sender(&self, name: &str) -> Result<()> {
        let name = name.trim();
        if name.is_empty() {
            return Err(Error::Invalid("name the computer that sends webhooks".into()));
        }
        self.write(|c| {
            c.execute(
                "INSERT INTO meta (key, value) VALUES ('webhooks_sender', ?1) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [name],
            )?;
            // Other open boards show the new sender.
            c.execute("UPDATE meta SET value = value + 1 WHERE key = 'changes'", [])?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::MIGRATIONS;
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

    fn hook(url: &str) -> WebhookPatch {
        WebhookPatch { url: Some(url.into()), ..Default::default() }
    }

    #[test]
    fn a_new_board_gets_the_fork_migrations_and_kanzo_keeps_its_version() {
        let (_dir, s) = store();
        assert_eq!(meta(&s, "fork_version"), Some(FORK_MIGRATIONS.len().to_string()));
        assert_eq!(meta(&s, "schema_version"), Some(MIGRATIONS.len().to_string()));
        assert!(s.webhooks().unwrap().is_empty());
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
        s.add_webhook(hook("https://example.com/hook"), "mac").unwrap();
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
        assert!(s.webhooks().unwrap().is_empty());
    }

    #[test]
    fn a_board_from_a_newer_fuda_is_refused() {
        let (_dir, s) = store();
        let newer = FORK_MIGRATIONS.len() + 1;
        s.conn.execute("UPDATE meta SET value = ?1 WHERE key = 'fork_version'", [newer.to_string()]).unwrap();
        assert!(s.migrate().unwrap_err().to_string().contains("newer version of Fuda"));
        assert_eq!(meta(&s, "fork_version"), Some(newer.to_string()));
    }

    #[test]
    fn webhooks_are_added_changed_and_deleted() {
        let (_dir, s) = store();
        s.create_project("api", "", None).unwrap();
        let changes = s.changes().unwrap();
        let w = s
            .add_webhook(
                WebhookPatch {
                    url: Some(" https://example.com/hook ".into()),
                    secret: Some("s3cret".into()),
                    kinds: Some("task.moved, comment.added,task.moved".into()),
                    project: Some("API".into()),
                    status_to: Some("review".into()),
                    ..Default::default()
                },
                "mac",
            )
            .unwrap();
        assert!(s.changes().unwrap() > changes);
        assert_eq!(w.url, "https://example.com/hook");
        assert_eq!(w.kinds, ["task.moved", "comment.added"]);
        assert_eq!((w.project.as_deref(), w.status_to.as_deref()), (Some("api"), Some("review")));
        assert!(w.enabled && w.has_secret && !w.created_at.is_empty());
        let json = serde_json::to_string(&w).unwrap();
        assert!(!json.contains("s3cret") && json.contains("\"has_secret\":true"));

        let changes = s.changes().unwrap();
        let w = s.update_webhook(w.id, WebhookPatch { enabled: Some(false), ..Default::default() }).unwrap();
        assert!(s.changes().unwrap() > changes);
        assert!(!w.enabled && w.has_secret && w.project.is_some(), "the rest is kept");
        let patch = WebhookPatch {
            kinds: Some("".into()),
            project: Some("".into()),
            status_to: Some("".into()),
            secret: Some("".into()),
            ..Default::default()
        };
        let w = s.update_webhook(w.id, patch).unwrap();
        assert!(w.kinds.is_empty() && w.project.is_none() && w.status_to.is_none() && !w.has_secret);
        assert_eq!(s.webhooks().unwrap().len(), 1);

        let changes = s.changes().unwrap();
        s.delete_webhook(w.id).unwrap();
        assert!(s.changes().unwrap() > changes);
        assert!(s.webhooks().unwrap().is_empty());
        assert!(matches!(s.delete_webhook(w.id), Err(Error::NotFound(_))));
        assert!(matches!(s.update_webhook(w.id, WebhookPatch::default()), Err(Error::NotFound(_))));
    }

    #[test]
    fn a_deleted_project_takes_its_webhooks_along() {
        let (_dir, s) = store();
        s.create_project("api", "", None).unwrap();
        s.add_webhook(WebhookPatch { project: Some("api".into()), ..hook("https://a.example") }, "mac").unwrap();
        s.add_webhook(hook("https://b.example"), "mac").unwrap();
        s.delete_project("api").unwrap();
        let left: Vec<_> = s.webhooks().unwrap().into_iter().map(|w| w.url).collect();
        assert_eq!(left, ["https://b.example"]);
    }

    #[test]
    fn webhooks_refuse_what_they_cannot_use() {
        let (_dir, s) = store();
        for url in
            ["", "ftp://x", "-o/tmp/x", "https://", "http://a b", "https://a\nb", "https://a\u{7f}", "example.com"]
        {
            assert!(matches!(s.add_webhook(hook(url), "mac"), Err(Error::Invalid(_))), "{url:?}");
        }
        assert!(s.add_webhook(WebhookPatch::default(), "mac").is_err(), "no url");
        let bad =
            |patch: WebhookPatch| s.add_webhook(WebhookPatch { url: Some("https://a.example".into()), ..patch }, "mac");
        assert!(matches!(
            bad(WebhookPatch { kinds: Some("task.moved,task.exploded".into()), ..Default::default() }),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            bad(WebhookPatch { status_to: Some("backlog".into()), ..Default::default() }),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            bad(WebhookPatch { project: Some("nope".into()), ..Default::default() }),
            Err(Error::NotFound(_))
        ));
        assert!(s.webhooks().unwrap().is_empty(), "nothing refused was saved");
        assert_eq!(s.webhooks_sender().unwrap(), None);

        let w = s.add_webhook(hook("http://localhost:9000/x?a=1"), "mac").unwrap();
        let changes = s.changes().unwrap();
        assert!(s.update_webhook(w.id, hook("-K/etc/passwd")).is_err());
        assert_eq!(s.changes().unwrap(), changes);
        assert_eq!(s.webhook(w.id).unwrap().url, "http://localhost:9000/x?a=1");
    }

    #[test]
    fn the_first_webhook_picks_the_computer_that_sends() {
        let (_dir, s) = store();
        assert_eq!(s.webhooks_sender().unwrap(), None);
        s.add_webhook(hook("https://a.example"), "mac").unwrap();
        assert_eq!(s.webhooks_sender().unwrap().as_deref(), Some("mac"));
        s.add_webhook(hook("https://b.example"), "linux").unwrap();
        assert_eq!(s.webhooks_sender().unwrap().as_deref(), Some("mac"), "the sender stays");

        let changes = s.changes().unwrap();
        s.set_webhooks_sender(" linux ").unwrap();
        assert!(s.changes().unwrap() > changes);
        assert_eq!(s.webhooks_sender().unwrap().as_deref(), Some("linux"));
        assert!(matches!(s.set_webhooks_sender("  "), Err(Error::Invalid(_))));
    }

    #[test]
    fn a_lost_cursor_looks_back_a_minute_at_most() {
        let (_dir, s) = store();
        s.conn
            .execute_batch(
                "INSERT INTO events (at, kind, task_id, project_id) VALUES ('2020-01-01T00:00:00Z', 'task.created', 1, 1);
                 INSERT INTO events (kind, task_id, project_id) VALUES ('task.created', 2, 1);",
            )
            .unwrap();
        // A webhook from 2019 doesn't replay 2020: only the last minute is sent again.
        assert_eq!(s.last_event_before("2019-01-01T00:00:00Z").unwrap(), 1);
        assert_eq!(s.last_event_before("9999-01-01T00:00:00Z").unwrap(), 2);
    }
}
