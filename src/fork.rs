//! What Fuda adds to Kanzo's database, kept apart so the fork stays easy to rebase.
//!
//! Fork migrations have their own track, `fork_version` in `meta`, next to Kanzo's
//! `schema_version`, which they never touch: a board used by Fuda still opens in Kanzo,
//! which ignores the extra tables. Every fork table and trigger starts with `fuda_`, so a
//! future Kanzo migration can't create one with the same name.
//!
//! A child module of `store` (see the `#[path]` there), so it reaches the store's private
//! connection and `write` without changing a line of Kanzo's code.

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;

use super::{BACKLOG, Comment, DONE, Error, ImagesOf, NOW, Result, STATUSES, Store, check_image, clean_author, tasks};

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
    // Files other than images, saved in `files/` (see `attachments`); images stay in `images`.
    // `computer` saved the file: one over `attachments::SYNC_LIMIT` is only there.
    "CREATE TABLE fuda_attachments (
         id         INTEGER PRIMARY KEY AUTOINCREMENT,
         task_id    INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
         comment_id INTEGER REFERENCES comments(id) ON DELETE CASCADE,
         file       TEXT NOT NULL,
         name       TEXT NOT NULL,
         size       INTEGER NOT NULL,
         computer   TEXT NOT NULL,
         created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
     );
     CREATE INDEX fuda_attachments_by_task ON fuda_attachments(task_id);
     CREATE TRIGGER fuda_attachments_insert AFTER INSERT ON fuda_attachments BEGIN UPDATE meta SET value = value + 1 WHERE key = 'changes'; END;
     CREATE TRIGGER fuda_attachments_update AFTER UPDATE ON fuda_attachments BEGIN UPDATE meta SET value = value + 1 WHERE key = 'changes'; END;
     CREATE TRIGGER fuda_attachments_delete AFTER DELETE ON fuda_attachments BEGIN UPDATE meta SET value = value + 1 WHERE key = 'changes'; END;",
    // The columns added to the board, and the label, color and WIP limit of any column; a
    // board's own column (backlog, todo, doing, review, done) gets a row once one is set.
    // `position` places an added column among the board's own (see `COLUMN_STEP`).
    // A task can only go to a column that exists, even written by hand or while its column
    // is being deleted; a task already elsewhere, from an old Kanzo, is left alone.
    "CREATE TABLE fuda_columns (
         key      TEXT PRIMARY KEY,
         label    TEXT,
         position INTEGER NOT NULL,
         color    TEXT,
         wip      INTEGER
     );
     CREATE TRIGGER fuda_columns_insert AFTER INSERT ON fuda_columns BEGIN UPDATE meta SET value = value + 1 WHERE key = 'changes'; END;
     CREATE TRIGGER fuda_columns_update AFTER UPDATE ON fuda_columns BEGIN UPDATE meta SET value = value + 1 WHERE key = 'changes'; END;
     CREATE TRIGGER fuda_columns_delete AFTER DELETE ON fuda_columns BEGIN UPDATE meta SET value = value + 1 WHERE key = 'changes'; END;
     CREATE TRIGGER fuda_tasks_status_insert BEFORE INSERT ON tasks
     WHEN new.status NOT IN ('backlog', 'todo', 'doing', 'review', 'done')
         AND NOT EXISTS (SELECT 1 FROM fuda_columns WHERE key = new.status) BEGIN
         SELECT RAISE(ABORT, 'fuda: no such column; reload the board');
     END;
     CREATE TRIGGER fuda_tasks_status_update BEFORE UPDATE OF status ON tasks
     WHEN new.status IS NOT old.status AND new.status NOT IN ('backlog', 'todo', 'doing', 'review', 'done')
         AND NOT EXISTS (SELECT 1 FROM fuda_columns WHERE key = new.status) BEGIN
         SELECT RAISE(ABORT, 'fuda: no such column; reload the board');
     END;",
];

/// What a fork trigger refused, as `RAISE` words it after `fuda: `, for `Error::Invalid`.
pub(super) fn refusal(e: &rusqlite::Error) -> Option<String> {
    match e {
        rusqlite::Error::SqliteFailure(_, Some(m)) => m.strip_prefix("fuda: ").map(String::from),
        _ => None,
    }
}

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

/// A file attached to a task, or to one of its comments.
#[derive(Debug, Clone, Serialize)]
pub struct Attachment {
    pub id: i64,
    pub task_id: i64,
    pub comment_id: Option<i64>,
    /// `<hash16>.<ext>` in `home.files()`.
    pub file: String,
    /// What people see and download it as.
    pub name: String,
    pub size: i64,
    /// The computer that saved it, the only one that has it when it is too big to sync.
    pub computer: String,
    pub created_at: String,
}

/// A saved file to attach, as `attachments::saved` reads it from the disk.
#[derive(Debug, Clone)]
pub struct NewFile {
    pub file: String,
    pub name: String,
    pub size: i64,
    pub computer: String,
}

/// A file the board saved, with a clean name of the same type.
fn check_file(f: &NewFile) -> Result<NewFile> {
    let ext = f.file.split_once('.').map(|(_, ext)| ext);
    if !crate::attachments::valid_file(&f.file) || f.size < 0 {
        return Err(Error::Invalid(format!("{:?} is not a file Fuda saved", f.file)));
    }
    let name = crate::attachments::clean_name(&f.name).map_err(Error::Invalid)?;
    if crate::attachments::ext_of(&name) != ext {
        return Err(Error::Invalid(format!("{name:?} is not a .{} file", ext.unwrap_or_default())));
    }
    Ok(NewFile { name, computer: f.computer.trim().to_string(), ..f.clone() })
}

fn insert_file(c: &Connection, task_id: i64, comment_id: Option<i64>, f: &NewFile) -> Result<i64> {
    c.execute(
        "INSERT INTO fuda_attachments (task_id, comment_id, file, name, size, computer) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![task_id, comment_id, f.file, f.name, f.size, f.computer],
    )?;
    Ok(c.last_insert_rowid())
}

impl Store {
    const ATTACHMENT_SELECT: &str =
        "SELECT id, task_id, comment_id, file, name, size, computer, created_at FROM fuda_attachments";

    fn attachment_row(r: &Row) -> rusqlite::Result<Attachment> {
        Ok(Attachment {
            id: r.get(0)?,
            task_id: r.get(1)?,
            comment_id: r.get(2)?,
            file: r.get(3)?,
            name: r.get(4)?,
            size: r.get(5)?,
            computer: r.get(6)?,
            created_at: r.get(7)?,
        })
    }

    /// Attaches a saved file to the task, or to its comment `comment_id`.
    pub fn add_attachment(&self, task_id: i64, comment_id: Option<i64>, file: &NewFile) -> Result<Attachment> {
        let file = check_file(file)?;
        self.get_task(task_id)?;
        let id = self.write(|c| {
            if let Some(comment) = comment_id {
                let on: Option<i64> =
                    c.query_row("SELECT task_id FROM comments WHERE id = ?1", [comment], |r| r.get(0)).optional()?;
                if on != Some(task_id) {
                    return Err(Error::NotFound(format!("no comment {comment} on task {task_id}")));
                }
            }
            insert_file(c, task_id, comment_id, &file)
        })?;
        self.attachment(id)
    }

    /// The task's attachments, its comments' too, oldest first.
    pub fn list_attachments(&self, task_id: i64) -> Result<Vec<Attachment>> {
        let sql = format!("{} WHERE task_id = ?1 ORDER BY id", Self::ATTACHMENT_SELECT);
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt.query_map([task_id], Self::attachment_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn attachment(&self, id: i64) -> Result<Attachment> {
        let sql = format!("{} WHERE id = ?1", Self::ATTACHMENT_SELECT);
        self.conn
            .query_row(&sql, [id], Self::attachment_row)
            .optional()?
            .ok_or_else(|| Error::NotFound(format!("no attachment {id}")))
    }

    pub fn delete_attachment(&self, id: i64) -> Result<Attachment> {
        let attachment = self.attachment(id)?;
        self.conn.execute("DELETE FROM fuda_attachments WHERE id = ?1", [id])?;
        Ok(attachment)
    }

    /// The files attached where `of` is about to be deleted; an image has none.
    pub fn attachment_files(&self, of: &ImagesOf) -> Result<Vec<String>> {
        let (sql, id) = match of {
            ImagesOf::Tasks(ids) => {
                let mut files = Vec::new();
                for id in ids {
                    files.extend(self.attachment_files(&ImagesOf::Task(*id))?);
                }
                return Ok(files);
            }
            ImagesOf::Image(_) => return Ok(Vec::new()),
            ImagesOf::Comment(id) => ("SELECT DISTINCT file FROM fuda_attachments WHERE comment_id = ?1", id),
            ImagesOf::Task(id) => ("SELECT DISTINCT file FROM fuda_attachments WHERE task_id = ?1", id),
            ImagesOf::Project(id) => (
                "SELECT DISTINCT a.file FROM fuda_attachments a JOIN tasks t ON t.id = a.task_id WHERE t.project_id = ?1",
                id,
            ),
        };
        let mut stmt = self.conn.prepare_cached(sql)?;
        let rows = stmt.query_map([id], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Those of `files` no attachment uses any more.
    pub fn unused_attachments(&self, files: Vec<String>) -> Result<Vec<String>> {
        let mut used = self.conn.prepare_cached("SELECT EXISTS (SELECT 1 FROM fuda_attachments WHERE file = ?1)")?;
        let mut unused = Vec::new();
        for file in files {
            if !used.query_row([&file], |r| r.get::<_, bool>(0))? && !unused.contains(&file) {
                unused.push(file);
            }
        }
        Ok(unused)
    }

    /// A comment with its images and files, all or none. Its body may be empty when it has one.
    pub fn add_comment_with_files(
        &self,
        task_id: i64,
        author: &str,
        body: &str,
        images: &[String],
        files: &[NewFile],
    ) -> Result<Comment> {
        if files.is_empty() {
            return self.add_comment(task_id, author, body, images);
        }
        let body = body.trim();
        images.iter().try_for_each(|f| check_image(f))?;
        let files = files.iter().map(check_file).collect::<Result<Vec<_>>>()?;
        let author = clean_author(author);
        self.get_task(task_id)?;
        let id = self.write(|c| {
            let id = Self::insert_comment(c, task_id, author, body)?;
            let mut insert = c.prepare("INSERT INTO images (task_id, comment_id, file) VALUES (?1, ?2, ?3)")?;
            for file in images {
                insert.execute(params![task_id, id, file])?;
            }
            for file in &files {
                insert_file(c, task_id, Some(id), file)?;
            }
            Ok(id)
        })?;
        self.get_comment(id)
    }
}

/// Where the board's own columns sit; added ones go between them, `position` apart by one.
const COLUMN_STEP: i64 = 1000;
/// Keeps the board readable, and each gap between own columns far from full.
const MAX_ADDED: usize = 20;
const LABEL_MAX: usize = 40;
const KEY_MAX: usize = 32;
const WIP_MAX: i64 = 999;

/// A column as Settings and the board's headers show it.
#[derive(Debug, Clone, Serialize)]
pub struct Column {
    /// What `tasks.status` holds; never changes.
    pub key: String,
    /// None shows the key, as the board always did.
    pub label: Option<String>,
    /// `#rrggbb`; none is the column's usual color.
    pub color: Option<String>,
    /// Shown, never enforced.
    pub wip: Option<i64>,
    /// Added to the board: it can move and be deleted. The board's own columns keep their
    /// place and their role for agents.
    pub custom: bool,
    /// The board's tasks in it, in every project and all of done.
    pub count: i64,
}

/// For `add_column`, which needs `label`, and `update_column`, which changes what is set.
#[derive(Debug, Default)]
pub struct ColumnPatch {
    /// "" gives one of the board's own columns its usual name back.
    pub label: Option<String>,
    /// `#rrggbb`; "" clears it.
    pub color: Option<String>,
    /// 0 clears it.
    pub wip: Option<i64>,
    /// The column it comes after, from todo to the one before done; only an added column moves.
    /// Without it, a new column goes just before done.
    pub after: Option<String>,
}

/// The place of one of the board's own columns: backlog, then todo, doing, review and done.
fn own_position(key: &str) -> Option<i64> {
    if key == BACKLOG {
        return Some(0);
    }
    STATUSES.iter().position(|s| *s == key).map(|i| (i as i64 + 1) * COLUMN_STEP)
}

/// `statuses`, the board's own columns, with the added ones in their places, for `Store::open`.
/// Before the fork's migrations there is no `fuda_columns`, and nothing to add.
pub(super) fn with_columns(c: &Connection, mut statuses: Vec<String>) -> Vec<String> {
    let added: Vec<(String, i64)> = c
        .prepare(
            "SELECT key, position FROM fuda_columns
             WHERE key NOT IN ('backlog', 'todo', 'doing', 'review', 'done') ORDER BY position, key",
        )
        .and_then(|mut stmt| stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
        .unwrap_or_default();
    for (key, position) in added {
        // Never before todo nor after done, whatever the row says.
        let position = position.clamp(COLUMN_STEP + 1, STATUSES.len() as i64 * COLUMN_STEP - 1);
        let at = statuses.iter().position(|s| own_position(s).is_some_and(|p| p > position));
        statuses.insert(at.unwrap_or(statuses.len()), key);
    }
    statuses
}

/// The board's columns as they are in the database now, not when the store opened.
fn column_order(c: &Connection) -> Result<Vec<String>> {
    let backlog = c
        .query_row("SELECT value FROM meta WHERE key = 'backlog'", [], |r| r.get::<_, String>(0))
        .optional()?
        .is_some_and(|v| v == "1");
    Ok(with_columns(c, backlog.then_some(BACKLOG).into_iter().chain(STATUSES).map(String::from).collect()))
}

/// Where a column placed after `after` goes in `order`; without `after`, just before done.
fn after_index(order: &[String], after: Option<&str>) -> Result<usize> {
    let Some(after) = after.map(str::trim).filter(|a| !a.is_empty()) else {
        return Ok(order.iter().position(|k| k == DONE).unwrap_or(order.len()));
    };
    if after == BACKLOG || after == DONE {
        return Err(Error::Invalid(format!("an added column goes between todo and done, so not after {after}")));
    }
    order.iter().position(|k| k == after).map(|i| i + 1).ok_or_else(|| unknown_column(after, order))
}

fn unknown_column(key: &str, order: &[String]) -> Error {
    Error::Invalid(format!("no column {key:?}; use one of: {}", order.join(", ")))
}

/// Numbers the added columns 1, 2, … after the own column before them, as `order` places them.
fn place_added(c: &Connection, order: &[String]) -> Result<()> {
    let mut update = c.prepare("UPDATE fuda_columns SET position = ?1 WHERE key = ?2 AND position IS NOT ?1")?;
    let (mut base, mut rank) = (0, 0);
    for key in order {
        match own_position(key) {
            Some(p) => (base, rank) = (p, 0),
            None => {
                rank += 1;
                update.execute(params![base + rank, key])?;
            }
        }
    }
    Ok(())
}

fn column_list(c: &Connection) -> Result<Vec<Column>> {
    let mut counts: HashMap<String, i64> = c
        .prepare("SELECT status, count(*) FROM tasks GROUP BY status")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    type Set = (Option<String>, Option<String>, Option<i64>);
    let mut set: HashMap<String, Set> = c
        .prepare("SELECT key, label, color, wip FROM fuda_columns")?
        .query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(column_order(c)?
        .into_iter()
        .map(|key| {
            let (label, color, wip) = set.remove(&key).unwrap_or_default();
            let count = counts.remove(&key).unwrap_or(0);
            Column { custom: own_position(&key).is_none(), key, label, color, wip, count }
        })
        .collect())
}

/// Trimmed, one line; none when empty.
fn clean_label(label: &str) -> Result<Option<String>> {
    let label = label.trim();
    if label.chars().count() > LABEL_MAX || label.chars().any(char::is_control) {
        return Err(Error::Invalid(format!("a column's name is one line of at most {LABEL_MAX} characters")));
    }
    Ok((!label.is_empty()).then(|| label.to_string()))
}

/// `#rrggbb`, which the page puts in its style as it is; none when empty.
fn clean_color(color: &str) -> Result<Option<String>> {
    let color = color.trim();
    if color.is_empty() {
        return Ok(None);
    }
    let hex = color.strip_prefix('#').filter(|h| h.len() == 6 && h.chars().all(|ch| ch.is_ascii_hexdigit()));
    match hex {
        Some(_) => Ok(Some(color.to_ascii_lowercase())),
        None => Err(Error::Invalid(format!("not a color: {color:?}; use #rrggbb"))),
    }
}

fn clean_wip(wip: i64) -> Result<Option<i64>> {
    match wip {
        0 => Ok(None),
        1..=WIP_MAX => Ok(Some(wip)),
        _ => Err(Error::Invalid(format!("a WIP limit is from 1 to {WIP_MAX}, or 0 for none"))),
    }
}

/// The key of a new column named `label`: lowercase letters without accents, digits and dashes.
fn column_key(label: &str) -> String {
    let mut key = String::new();
    for ch in label.chars().flat_map(char::to_lowercase) {
        let ch = match ch {
            'à' | 'á' | 'â' | 'ã' | 'ä' => 'a',
            'è' | 'é' | 'ê' | 'ë' => 'e',
            'ì' | 'í' | 'î' | 'ï' => 'i',
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' => 'o',
            'ù' | 'ú' | 'û' | 'ü' => 'u',
            'ç' => 'c',
            'ñ' => 'n',
            ch => ch,
        };
        if ch.is_ascii_alphanumeric() {
            key.push(ch);
        } else if !key.is_empty() && !key.ends_with('-') {
            key.push('-');
        }
    }
    key.truncate(KEY_MAX);
    key.trim_end_matches('-').to_string()
}

impl Store {
    /// The board's columns in order, with what Settings set on them.
    pub fn columns(&self) -> Result<Vec<Column>> {
        column_list(&self.conn)
    }

    fn column(&self, key: &str) -> Result<Column> {
        column_list(&self.conn)?
            .into_iter()
            .find(|col| col.key == key)
            .ok_or_else(|| Error::NotFound(format!("no column {key:?}")))
    }

    /// Its key comes from its label, and stays when the label changes.
    pub fn add_column(&self, patch: ColumnPatch) -> Result<Column> {
        let label = clean_label(patch.label.as_deref().unwrap_or(""))?
            .ok_or_else(|| Error::Invalid("a column needs a name".into()))?;
        let key = column_key(&label);
        if key.is_empty() {
            return Err(Error::Invalid("a column's name needs a letter or a digit".into()));
        }
        let color = patch.color.as_deref().map(clean_color).transpose()?.flatten();
        let wip = patch.wip.map(clean_wip).transpose()?.flatten();
        self.write(|c| {
            let mut order = column_order(c)?;
            if own_position(&key).is_some() || order.contains(&key) {
                return Err(Error::Invalid(format!("there is already a column {key:?}")));
            }
            if order.iter().filter(|k| own_position(k).is_none()).count() >= MAX_ADDED {
                return Err(Error::Invalid(format!("a board has at most {MAX_ADDED} added columns")));
            }
            let at = after_index(&order, patch.after.as_deref())?;
            order.insert(at, key.clone());
            c.execute(
                "INSERT INTO fuda_columns (key, label, position, color, wip) VALUES (?1, ?2, 0, ?3, ?4)",
                params![key, label, color, wip],
            )?;
            place_added(c, &order)
        })?;
        self.column(&key)
    }

    pub fn update_column(&self, key: &str, patch: ColumnPatch) -> Result<Column> {
        let own = own_position(key);
        let after = patch.after.as_deref().map(str::trim);
        if own.is_some() && after.is_some() {
            return Err(Error::Invalid(format!("{key} keeps its place; only added columns move")));
        }
        if after == Some(key) {
            return Err(Error::Invalid("a column can't go after itself".into()));
        }
        let label = patch.label.as_deref().map(clean_label).transpose()?;
        if own.is_none() && label == Some(None) {
            return Err(Error::Invalid("an added column needs a name".into()));
        }
        let color = patch.color.as_deref().map(clean_color).transpose()?;
        let wip = patch.wip.map(clean_wip).transpose()?;
        self.write(|c| {
            let mut order = column_order(c)?;
            if !order.iter().any(|k| k == key) {
                return Err(Error::NotFound(format!("no column {key:?}")));
            }
            if let Some(position) = own {
                c.execute(
                    "INSERT INTO fuda_columns (key, position) VALUES (?1, ?2) ON CONFLICT(key) DO NOTHING",
                    params![key, position],
                )?;
            }
            c.execute(
                "UPDATE fuda_columns SET label = iif(?2, ?3, label), color = iif(?4, ?5, color), wip = iif(?6, ?7, wip)
                 WHERE key = ?1",
                params![
                    key,
                    label.is_some(),
                    label.flatten(),
                    color.is_some(),
                    color.flatten(),
                    wip.is_some(),
                    wip.flatten()
                ],
            )?;
            if let Some(after) = after {
                order.retain(|k| k != key);
                let at = after_index(&order, Some(after))?;
                order.insert(at, key.to_string());
                place_added(c, &order)?;
            }
            Ok(())
        })?;
        self.column(key)
    }

    /// Deletes an added column, after moving its tasks, from every project, to the end of `to`
    /// in their order, as a move would (one task.moved each, escalation cleared). Webhooks for
    /// moves into it are turned off rather than left to hear of nothing. Says how many moved.
    pub fn delete_column(&self, key: &str, to: Option<&str>) -> Result<usize> {
        if own_position(key).is_some() {
            return Err(Error::Invalid(format!("{key} is one of the board's own columns; it can't be deleted")));
        }
        let to = to.map(str::trim).filter(|t| !t.is_empty());
        self.write(|c| {
            let order = column_order(c)?;
            if !order.iter().any(|k| k == key) {
                return Err(Error::NotFound(format!("no column {key:?}")));
            }
            let ids: Vec<i64> = c
                .prepare("SELECT id FROM tasks WHERE status = ?1 ORDER BY position, id")?
                .query_map([key], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            match to {
                Some(to) if to == key => {
                    return Err(Error::Invalid(format!("the tasks can't move to {key}, the column being deleted")));
                }
                Some(to) if !order.iter().any(|k| k == to) => {
                    let others: Vec<String> = order.into_iter().filter(|k| k != key).collect();
                    return Err(unknown_column(to, &others));
                }
                Some(to) => {
                    let mut position = Self::end_of_column(c, to, 0)?;
                    let mut update = c.prepare(&format!(
                        "UPDATE tasks SET status = ?1, position = ?2, escalated = 0, updated_at = {NOW} WHERE id = ?3"
                    ))?;
                    for id in &ids {
                        update.execute(params![to, position, id])?;
                        position += 1.0;
                    }
                }
                None if !ids.is_empty() => {
                    let n = ids.len() as i64;
                    return Err(Error::Invalid(format!(
                        "{key} holds {n} {}; choose a column to move them to",
                        tasks(n)
                    )));
                }
                None => {}
            }
            c.execute("UPDATE fuda_webhooks SET enabled = 0 WHERE status_to = ?1 AND enabled", [key])?;
            c.execute("DELETE FROM fuda_columns WHERE key = ?1", [key])?;
            Ok(ids.len())
        })
    }

    /// For `list_projects`: the columns' keys, only when some were added, as agents can't guess them.
    pub fn added_columns_line(&self) -> Option<String> {
        let statuses = self.statuses();
        statuses.iter().any(|s| own_position(s).is_none()).then(|| format!("Columns: {}.", statuses.join(", ")))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{MIGRATIONS, TaskPatch};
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
                 INSERT INTO tasks (project_id, title, status, position) VALUES (1, 'kept', 'todo', 1);
                 INSERT INTO tasks (project_id, title, status, position) VALUES (1, 'old column', 'qa', 1);",
            )
            .unwrap();
        }
        let s = Store::open(&path, None).unwrap();
        s.migrate().unwrap();
        assert_eq!(meta(&s, "fork_version"), Some(FORK_MIGRATIONS.len().to_string()));
        assert_eq!(meta(&s, "schema_version"), Some(MIGRATIONS.len().to_string()));
        assert_eq!(s.find_task("api#1").unwrap().title, "kept");
        let s = Store::open(&path, None).unwrap();
        assert_eq!(s.statuses(), STATUSES, "no column added");
        let old = s.update_task(2, TaskPatch { title: Some("renamed".into()), ..Default::default() }).unwrap();
        assert_eq!((old.title.as_str(), old.status.as_str()), ("renamed", "qa"), "a task in an old column stays");
        s.add_webhook(hook("https://example.com/hook"), "mac").unwrap();
    }

    #[test]
    fn a_board_from_a_newer_compatible_kanzo_still_gets_the_fork_tables() {
        let (_dir, s) = store();
        s.conn
            .execute_batch(&format!(
                "DROP TABLE fuda_webhooks; DROP TABLE fuda_attachments; DROP TABLE fuda_columns;
                 DROP TRIGGER fuda_tasks_status_insert; DROP TRIGGER fuda_tasks_status_update;
                 DELETE FROM meta WHERE key = 'fork_version';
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

    fn pdf(file: &str, name: &str) -> NewFile {
        NewFile { file: file.into(), name: name.into(), size: 240, computer: " mac ".into() }
    }

    #[test]
    fn attachments_are_added_listed_and_deleted() {
        let (_dir, s) = store();
        let p = s.create_project("api", "", None).unwrap();
        let t = s.create_task(p.id, "t", "").unwrap();
        let changes = s.changes().unwrap();
        let a = s.add_attachment(t.id, None, &pdf("0123456789abcdef.pdf", "../Rapport\n.pdf")).unwrap();
        assert!(s.changes().unwrap() > changes);
        assert_eq!((a.task_id, a.comment_id, a.size), (t.id, None, 240));
        assert_eq!((a.name.as_str(), a.computer.as_str()), ("Rapport.pdf", "mac"));
        assert!(!a.created_at.is_empty());
        assert_eq!(s.attachment(a.id).unwrap().file, "0123456789abcdef.pdf");

        let c = s.add_comment(t.id, "me", "see", &[]).unwrap();
        let on_comment = s.add_attachment(t.id, Some(c.id), &pdf("fedcba9876543210.md", "notes.md")).unwrap();
        assert_eq!(on_comment.comment_id, Some(c.id));
        let names: Vec<_> = s.list_attachments(t.id).unwrap().into_iter().map(|a| a.name).collect();
        assert_eq!(names, ["Rapport.pdf", "notes.md"]);

        let changes = s.changes().unwrap();
        assert_eq!(s.delete_attachment(a.id).unwrap().id, a.id);
        assert!(s.changes().unwrap() > changes);
        assert!(matches!(s.attachment(a.id), Err(Error::NotFound(_))));
        assert!(matches!(s.delete_attachment(a.id), Err(Error::NotFound(_))));
        s.delete_comment(c.id).unwrap();
        assert!(s.list_attachments(t.id).unwrap().is_empty(), "a comment takes its files along");
    }

    #[test]
    fn attachments_refuse_what_the_board_did_not_save() {
        let (_dir, s) = store();
        let p = s.create_project("api", "", None).unwrap();
        let t = s.create_task(p.id, "t", "").unwrap();
        let other = s.create_task(p.id, "other", "").unwrap();
        let c = s.add_comment(other.id, "me", "elsewhere", &[]).unwrap();
        let ok = pdf("0123456789abcdef.pdf", "a.pdf");
        for bad in [
            pdf("../etc/passwd", "a.pdf"),
            pdf("0123456789abcdef.png", "a.png"),
            pdf("0123456789abcdef.pdf", "a.html"),
            pdf("0123456789abcdef.pdf", "a.txt"),
            pdf("0123456789abcdef.pdf", ""),
            NewFile { size: -1, ..ok.clone() },
        ] {
            assert!(matches!(s.add_attachment(t.id, None, &bad), Err(Error::Invalid(_))), "{bad:?}");
        }
        assert!(matches!(s.add_attachment(t.id + 9, None, &ok), Err(Error::NotFound(_))));
        let wrong = s.add_attachment(t.id, Some(c.id), &ok).unwrap_err();
        assert!(matches!(wrong, Error::NotFound(_)), "the comment is on another task");
        assert!(matches!(s.add_attachment(t.id, Some(c.id + 9), &ok), Err(Error::NotFound(_))));
        assert!(s.list_attachments(t.id).unwrap().is_empty());
        assert!(s.add_attachment(t.id, None, &pdf("0123456789abcdef.pdf", "UPPER.PDF")).is_ok());
    }

    #[test]
    fn a_comment_with_files_is_written_whole() {
        let (_dir, s) = store();
        let p = s.create_project("api", "", None).unwrap();
        let t = s.create_task(p.id, "t", "").unwrap();
        let image = vec!["6fec521a01297ab5.png".to_string()];
        let files = [pdf("0123456789abcdef.pdf", "a.pdf"), pdf("fedcba9876543210.csv", "b.csv")];
        let c = s.add_comment_with_files(t.id, " ", "  ", &image, &files).unwrap();
        assert_eq!((c.author.as_str(), c.body.as_str()), ("me", ""), "a file is enough");
        let attached = s.list_attachments(t.id).unwrap();
        assert_eq!(attached.len(), 2);
        assert!(attached.iter().all(|a| a.comment_id == Some(c.id)));
        assert_eq!(s.list_images(t.id).unwrap()[0].comment_id, Some(c.id));

        let bad = [pdf("0123456789abcdef.pdf", "a.pdf"), pdf("0123456789abcdef.pdf", "a.exe")];
        assert!(s.add_comment_with_files(t.id, "me", "x", &[], &bad).is_err());
        assert_eq!(s.list_comments(t.id).unwrap().len(), 1, "nothing of a refused comment is kept");
        assert_eq!(s.list_attachments(t.id).unwrap().len(), 2);
        assert!(s.add_comment_with_files(t.id, "me", " ", &[], &[]).is_err(), "nothing at all");
        assert!(matches!(s.add_comment_with_files(t.id + 9, "me", "", &[], &files), Err(Error::NotFound(_))));
    }

    #[test]
    fn deleting_finds_the_files_left_unused() {
        let (_dir, s) = store();
        let p = s.create_project("api", "", None).unwrap();
        let q = s.create_project("web", "", None).unwrap();
        let t = s.create_task(p.id, "t", "").unwrap();
        let u = s.create_task(q.id, "u", "").unwrap();
        let shared = pdf("0123456789abcdef.pdf", "a.pdf");
        let c = s.add_comment_with_files(t.id, "me", "", &[], &[pdf("fedcba9876543210.zip", "z.zip")]).unwrap();
        let a = s.add_attachment(t.id, None, &shared).unwrap();
        s.add_attachment(u.id, None, &NewFile { name: "same.pdf".into(), ..shared.clone() }).unwrap();

        assert!(s.attachment_files(&ImagesOf::Image(a.id)).unwrap().is_empty());
        assert_eq!(s.attachment_files(&ImagesOf::Comment(c.id)).unwrap(), ["fedcba9876543210.zip"]);
        assert_eq!(s.attachment_files(&ImagesOf::Task(t.id)).unwrap().len(), 2);
        assert_eq!(s.attachment_files(&ImagesOf::Tasks(vec![t.id, u.id])).unwrap().len(), 3);
        assert_eq!(s.attachment_files(&ImagesOf::Project(q.id)).unwrap(), ["0123456789abcdef.pdf"]);

        let files = s.attachment_files(&ImagesOf::Tasks(vec![t.id, u.id])).unwrap();
        s.delete_task(t.id).unwrap();
        assert_eq!(s.unused_attachments(files.clone()).unwrap(), ["fedcba9876543210.zip"], "u still has the PDF");
        s.delete_project("web").unwrap();
        let mut unused = s.unused_attachments(files).unwrap();
        unused.sort();
        assert_eq!(unused, ["0123456789abcdef.pdf", "fedcba9876543210.zip"]);
    }

    fn reopen(dir: &tempfile::TempDir) -> Store {
        Store::open(&dir.path().join("kanzo.db"), None).unwrap()
    }

    #[test]
    fn added_columns_open_in_their_places_and_tasks_only_go_to_columns_that_exist() {
        let (dir, s) = store();
        s.conn
            .execute_batch(
                "INSERT INTO fuda_columns (key, label, position) VALUES ('qa', 'QA', 3001), ('spec', 'Spec', 1001),
                 ('doing', 'En cours', 2000), ('stray', 'Stray', 9999)",
            )
            .unwrap();
        assert_eq!(reopen(&dir).statuses(), ["todo", "spec", "doing", "review", "qa", "stray", "done"]);
        let p = s.create_project("api", "", None).unwrap();
        let t = s.create_task(p.id, "t", "").unwrap();
        let sql = "INSERT INTO tasks (project_id, title, status, position) VALUES (?1, 'x', 'nope', 1)";
        let err = Error::from(s.conn.execute(sql, [p.id]).unwrap_err());
        assert!(matches!(&err, Error::Invalid(m) if m == "no such column; reload the board"), "{err}");
        let update = s.conn.execute("UPDATE tasks SET status = 'nope' WHERE id = ?1", [t.id]);
        assert!(update.unwrap_err().to_string().contains("no such column"));
        s.conn.execute("UPDATE tasks SET status = 'qa' WHERE id = ?1", [t.id]).unwrap();
        s.conn.execute("UPDATE tasks SET title = 'kept' WHERE id = ?1", [t.id]).unwrap();
    }

    fn column(label: &str, after: Option<&str>) -> ColumnPatch {
        ColumnPatch { label: Some(label.into()), after: after.map(String::from), ..Default::default() }
    }

    fn status(s: &str) -> TaskPatch {
        TaskPatch { status: Some(s.into()), ..Default::default() }
    }

    #[test]
    fn an_added_column_takes_tasks_and_agents_keep_to_theirs() {
        let (dir, s) = store();
        let qa = s.add_column(column("QA", Some("review"))).unwrap();
        assert_eq!((qa.key.as_str(), qa.label.as_deref(), qa.custom, qa.count), ("qa", Some("QA"), true, 0));
        let s = reopen(&dir);
        assert_eq!(s.statuses(), ["todo", "doing", "review", "qa", "done"]);
        let p = s.create_project("api", "", None).unwrap();
        let t = s.create_task(p.id, "check", "").unwrap();
        assert_eq!(s.update_task(t.id, status("qa")).unwrap().status, "qa");
        assert_eq!(s.create_task_in(p.id, "new", status("qa")).unwrap().status, "qa");
        assert_eq!(s.move_task(t.id, "done", None).unwrap().status, "done");
        s.create_task(p.id, "next", "").unwrap();
        let next = s.next_task(None).unwrap().unwrap();
        assert_eq!((next.title.as_str(), next.status.as_str()), ("next", "doing"));
        assert!(s.create_task_in(p.id, "x", status("nope")).unwrap_err().to_string().contains("qa"));
    }

    #[test]
    fn added_columns_go_between_todo_and_done_in_the_order_asked() {
        let (dir, s) = store();
        s.add_column(column("QA", Some("review"))).unwrap();
        assert_eq!(s.add_column(column("Prêt à livrer !", None)).unwrap().key, "pret-a-livrer", "before done");
        s.add_column(column("Spec", Some("todo"))).unwrap();
        s.add_column(column("Design", Some("todo"))).unwrap();
        assert_eq!(
            reopen(&dir).statuses(),
            ["todo", "design", "spec", "doing", "review", "qa", "pret-a-livrer", "done"]
        );
        s.update_column("spec", ColumnPatch { after: Some("qa".into()), ..Default::default() }).unwrap();
        s.update_column("pret-a-livrer", ColumnPatch { after: Some("doing".into()), ..Default::default() }).unwrap();
        assert_eq!(
            reopen(&dir).statuses(),
            ["todo", "design", "doing", "pret-a-livrer", "review", "qa", "spec", "done"]
        );
        let keys: Vec<String> = s.columns().unwrap().into_iter().map(|c| c.key).collect();
        assert_eq!(keys, reopen(&dir).statuses());

        s.set_backlog(true).unwrap();
        assert_eq!(reopen(&dir).statuses()[..3], ["backlog", "todo", "design"]);
    }

    #[test]
    fn the_boards_own_columns_keep_their_place_and_role_but_take_a_name() {
        let (dir, s) = store();
        let doing = s
            .update_column(
                "doing",
                ColumnPatch {
                    label: Some(" En cours ".into()),
                    wip: Some(3),
                    color: Some("#3B82F6".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            (doing.label.as_deref(), doing.wip, doing.color.as_deref(), doing.custom),
            (Some("En cours"), Some(3), Some("#3b82f6"), false)
        );
        let s = reopen(&dir);
        assert_eq!(s.statuses(), STATUSES, "a name changes no key");
        let p = s.create_project("api", "", None).unwrap();
        s.create_task(p.id, "t", "").unwrap();
        assert_eq!(s.next_task(None).unwrap().unwrap().status, "doing");
        let doing = s
            .update_column("doing", ColumnPatch { label: Some(String::new()), wip: Some(0), ..Default::default() })
            .unwrap();
        assert_eq!(
            (doing.label, doing.wip, doing.color.as_deref()),
            (None, None, Some("#3b82f6")),
            "what isn't patched stays"
        );

        for key in ["todo", "doing", "review", "done", "backlog"] {
            assert!(s.delete_column(key, Some("todo")).unwrap_err().to_string().contains("can't be deleted"), "{key}");
        }
        let after = |a: &str| ColumnPatch { after: Some(a.into()), ..Default::default() };
        assert!(s.update_column("review", after("todo")).unwrap_err().to_string().contains("keeps its place"));
        s.add_column(column("QA", None)).unwrap();
        for bad in ["done", "backlog", "qa", "nope"] {
            assert!(s.update_column("qa", after(bad)).is_err(), "{bad}");
            assert!(bad == "qa" || s.add_column(column("Other", Some(bad))).is_err(), "{bad}");
        }
        assert!(matches!(s.update_column("backlog", ColumnPatch::default()), Err(Error::NotFound(_))), "off");
        assert!(matches!(s.update_column("nope", ColumnPatch::default()), Err(Error::NotFound(_))));
    }

    #[test]
    fn a_new_column_needs_a_good_name_color_and_limit() {
        let (_dir, s) = store();
        s.add_column(column("QA", None)).unwrap();
        for (label, color, wip) in [
            ("", None, None),
            ("  ", None, None),
            ("!!!", None, None),
            ("qa", None, None),
            ("Todo", None, None),
            ("Backlog", None, None),
            ("two\nlines", None, None),
            (&"x".repeat(41)[..], None, None),
            ("Ok", Some("red"), None),
            ("Ok", Some("#12345g"), None),
            ("Ok", None, Some(-1)),
            ("Ok", None, Some(1000)),
        ] {
            let patch = ColumnPatch { label: Some(label.into()), color: color.map(String::from), wip, after: None };
            assert!(matches!(s.add_column(patch), Err(Error::Invalid(_))), "{label:?} {color:?} {wip:?}");
        }
        assert!(matches!(
            s.update_column("qa", ColumnPatch { label: Some(String::new()), ..Default::default() }),
            Err(Error::Invalid(_))
        ));
        assert_eq!(s.add_column(column(&"long ".repeat(8), None)).unwrap().key.len(), 32);
        for i in 2..MAX_ADDED {
            s.add_column(column(&format!("c{i}"), None)).unwrap();
        }
        assert!(s.add_column(column("one more", None)).unwrap_err().to_string().contains("at most"));
    }

    #[test]
    fn deleting_a_column_moves_its_tasks_where_asked() {
        let (dir, s) = store();
        s.add_column(column("QA", Some("review"))).unwrap();
        let s = reopen(&dir);
        let (api, web) = (s.create_project("api", "", None).unwrap(), s.create_project("web", "", None).unwrap());
        let review = s.create_task_in(api.id, "already", status("review")).unwrap();
        let a = s.create_task_in(api.id, "a", status("qa")).unwrap();
        let b = s.create_task_in(web.id, "b", status("qa")).unwrap();
        s.update_task(b.id, TaskPatch { escalated: Some(true), ..Default::default() }).unwrap();
        s.move_task(b.id, "qa", Some(a.id)).unwrap();

        let err = s.delete_column("qa", None).unwrap_err();
        assert!(matches!(err, Error::Invalid(_)) && err.to_string().contains("holds 2 tasks"), "{err}");
        assert!(s.delete_column("qa", Some("qa")).is_err());
        assert!(s.delete_column("qa", Some("backlog")).unwrap_err().to_string().contains("no column \"backlog\""));
        assert!(matches!(s.delete_column("nope", Some("todo")), Err(Error::NotFound(_))));
        assert_eq!(s.get_task(a.id).unwrap().status, "qa", "a refusal moves nothing");

        let moved_before: i64 =
            s.conn.query_row("SELECT count(*) FROM events WHERE kind = 'task.moved'", [], |r| r.get(0)).unwrap();
        assert_eq!(s.delete_column("qa", Some("review")).unwrap(), 2);
        let tasks = s.list_tasks(None, Some("review")).unwrap();
        let titles: Vec<&str> = tasks.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, ["already", "b", "a"], "at the end, in their order");
        assert!(!s.get_task(b.id).unwrap().escalated, "a move ends the escalation");
        assert!(s.get_task(a.id).unwrap().updated_at >= review.updated_at);
        let moves: Vec<(String, String)> = s
            .conn
            .prepare("SELECT status_from, status_to FROM events WHERE kind = 'task.moved' ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .skip(moved_before as usize)
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(moves, [("qa".to_string(), "review".to_string()), ("qa".into(), "review".into())]);
        assert_eq!(reopen(&dir).statuses(), STATUSES);

        s.add_column(column("Empty", None)).unwrap();
        assert_eq!(s.delete_column("empty", None).unwrap(), 0, "an empty column needs nowhere to send tasks");
    }

    #[test]
    fn a_store_opened_before_a_column_went_cannot_put_tasks_in_it() {
        let (dir, s) = store();
        s.add_column(column("QA", None)).unwrap();
        let stale = reopen(&dir);
        let p = s.create_project("api", "", None).unwrap();
        let t = s.create_task(p.id, "t", "").unwrap();
        s.delete_column("qa", None).unwrap();
        // A store opened before the column went still lists it, but the database refuses.
        let err = stale.create_task_in(p.id, "late", status("qa")).unwrap_err();
        assert!(matches!(&err, Error::Invalid(m) if m == "no such column; reload the board"), "{err}");
        assert!(matches!(stale.update_task(t.id, status("qa")), Err(Error::Invalid(_))));
        assert_eq!(s.get_task(t.id).unwrap().status, "todo");
    }

    #[test]
    fn deleting_a_column_turns_off_its_webhooks() {
        let (dir, s) = store();
        s.add_column(column("QA", None)).unwrap();
        let s = reopen(&dir);
        let into = |status: &str| WebhookPatch { status_to: Some(status.into()), ..hook("https://example.com/h") };
        let qa = s.add_webhook(into("qa"), "mac").unwrap();
        let review = s.add_webhook(into("review"), "mac").unwrap();
        let any = s.add_webhook(hook("https://example.com/all"), "mac").unwrap();
        s.delete_column("qa", None).unwrap();
        let qa = s.webhook(qa.id).unwrap();
        assert!(!qa.enabled, "not left waiting for a column that is gone");
        assert_eq!(qa.status_to.as_deref(), Some("qa"), "nor widened to every column");
        assert!(s.webhook(review.id).unwrap().enabled && s.webhook(any.id).unwrap().enabled);
    }

    #[test]
    fn a_columns_count_is_the_whole_boards() {
        let (dir, s) = store();
        s.add_column(column("QA", None)).unwrap();
        let s = reopen(&dir);
        let (api, web) = (s.create_project("api", "", None).unwrap(), s.create_project("web", "", None).unwrap());
        s.create_task_in(api.id, "a", status("qa")).unwrap();
        s.create_task_in(web.id, "b", status("qa")).unwrap();
        for i in 0..60 {
            s.create_task_in(api.id, &format!("d{i}"), status("done")).unwrap();
        }
        let counts: Vec<(String, i64)> = s.columns().unwrap().into_iter().map(|c| (c.key, c.count)).collect();
        let want = [("todo", 0), ("doing", 0), ("review", 0), ("qa", 2), ("done", 60)];
        assert_eq!(counts, want.map(|(k, n)| (k.to_string(), n)));
    }
}
