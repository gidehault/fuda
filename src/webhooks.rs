//! Webhooks: each new event on the board is POSTed as JSON to the webhooks that want it, signed
//! with the webhook's secret, and sent with curl like Web Push.
//!
//! The webhooks follow the board (`fuda_webhooks`), but only one computer sends them: the one
//! `webhooks_sender` names, so two synced copies don't send each event twice. A computer that
//! joined a shared board sends nothing; the host does.
//!
//! Where this computer got to is `webhooks.json`, which stays here like `push.json`. Without one,
//! as for the first webhook, it starts from the events since the earliest webhook was added, so
//! a change made just after isn't missed. After the board was replaced, it starts at the newest
//! event and never replays older ones. While this computer doesn't send, its place keeps up with the newest event, so it
//! never resends what another computer sent. Each event is read once and handed to a small in-memory
//! queue, which tries each delivery again after 1, 10 and 60 seconds; a retry still waiting when
//! the board stops is lost.

use std::collections::VecDeque;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::home::Home;
use crate::share::Net;
use crate::store::{self, Error, HookEvent, Store, Webhook};

/// The last event this computer handled, in the data folder. fuda sync leaves it out, with its
/// temporary copy: each computer has its own place, and only one sends.
pub const FILE: &str = "webhooks.json";

/// How often the board is checked for new events; only a change opens it.
const WATCH_EVERY: Duration = Duration::from_secs(2);

/// Events read at once; the rest come on the next check.
const BATCH: usize = 100;

/// Deliveries waiting to be sent or tried again; past this, the oldest is dropped.
const QUEUE_MAX: usize = 100;

/// Deliveries sent at the same time.
const AT_ONCE: usize = 8;

/// The waits before each retry, after the first attempt.
const RETRY_AFTER: [Duration; 3] = [Duration::from_secs(1), Duration::from_secs(10), Duration::from_secs(60)];

/// One POST to one webhook.
#[derive(Debug, Clone, PartialEq)]
pub struct Delivery {
    /// The webhook's id, to check it still wants this before a retry.
    pub webhook: i64,
    pub url: String,
    /// `X-Fuda-Event`: the event's kind, or `ping`.
    pub kind: String,
    /// `X-Fuda-Delivery`: `<event id>-<event nonce in hex>`, the same on every retry, for a
    /// receiver to skip one it got. The nonce keeps it apart from the event with the same id on
    /// a replaced or diverged copy of the board.
    pub id: String,
    pub body: String,
    /// `X-Fuda-Signature`, when the webhook has a secret.
    pub signature: Option<String>,
}

/// Sends a delivery and says the HTTP status, or why there was none. curl outside tests.
type Transport = Arc<dyn Fn(&Delivery) -> Result<u16, String> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Cursor {
    event: i64,
    nonce: i64,
}

/// `sha256=<hex>` of the body, keyed with the webhook's secret.
fn sign(secret: &str, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes any key");
    mac.update(body);
    let hex: String = mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256={hex}")
}

/// A status filter only matches a task arriving in that column: moved there, or created there.
fn wants(w: &Webhook, e: &HookEvent) -> bool {
    w.enabled
        && (w.kinds.is_empty() || w.kinds.contains(&e.kind))
        && w.project_id.is_none_or(|p| p == e.project_id)
        && w.status_to
            .as_ref()
            .is_none_or(|s| matches!(e.kind.as_str(), "task.moved" | "task.created") && e.status_to.as_ref() == Some(s))
}

/// The JSON a webhook gets. `task` is the task as it is when the event is read, not when it
/// happened; a deleted task has only its id.
fn payload(store: &Store, e: &HookEvent) -> store::Result<Value> {
    let task = match store.get_task(e.task_id) {
        Ok(t) => json!({ "id": t.id, "key": t.key(), "title": t.title, "status": t.status }),
        Err(Error::NotFound(_)) => json!({ "id": e.task_id }),
        Err(err) => return Err(err),
    };
    Ok(json!({
        "id": e.id,
        "at": e.at,
        "kind": e.kind,
        "task": task,
        "project": e.project,
        "status_from": e.status_from,
        "status_to": e.status_to,
        "author": e.author,
    }))
}

fn delivery(w: &Webhook, kind: &str, id: String, body: String) -> Delivery {
    let signature = (!w.secret.is_empty()).then(|| sign(&w.secret, body.as_bytes()));
    Delivery { webhook: w.id, url: w.url.clone(), kind: kind.into(), id, body, signature }
}

/// Whether a retry may still go: its webhook is on, with the same address and secret, and this
/// computer still sends, on its own board. When the board can't be read, it doesn't go.
fn still_wanted(home: &Home, me: &str, d: &Delivery) -> bool {
    if matches!(Net::load(home), Net::Joined(_)) {
        return false;
    }
    let Ok(store) = home.store() else { return false };
    let Ok(w) = store.webhook(d.webhook) else { return false };
    let signature = (!w.secret.is_empty()).then(|| sign(&w.secret, d.body.as_bytes()));
    w.enabled
        && w.url == d.url
        && signature == d.signature
        && store.webhooks_sender().ok().flatten().as_deref() == Some(me)
}

fn delivery_id(e: &HookEvent) -> String {
    format!("{}-{:x}", e.id, e.nonce as u64)
}

fn read_cursor(file: &Path) -> Option<Cursor> {
    serde_json::from_slice(&std::fs::read(file).ok()?).ok()
}

/// Written beside it, then renamed, so a crash never leaves half a file.
fn write_cursor(file: &Path, cursor: Cursor) -> store::Result<()> {
    let temp = file.with_extension("json.tmp");
    let text = serde_json::to_vec(&cursor).map_err(|e| Error::Invalid(e.to_string()))?;
    let saved = std::fs::write(&temp, text).and_then(|()| std::fs::rename(&temp, file));
    saved.map_err(|e| Error::Invalid(format!("cannot save {FILE}: {e}")))
}

/// What this computer sends for the new events, its cursor saved past them, and whether more
/// events wait. Nothing unless it is the board's sender, with a webhook on, on its own board.
/// While it doesn't send, its cursor keeps up with the newest event, so it never sends what
/// came before it started again.
fn collect(home: &Home, me: &str) -> store::Result<(Vec<Delivery>, bool)> {
    let file = home.dir.join(FILE);
    let store = home.store()?;
    let hooks = store.webhooks()?;
    if hooks.is_empty() {
        // The first webhook starts from the board as it is then.
        let _ = std::fs::remove_file(&file);
        return Ok((Vec::new(), false));
    }
    let (oldest, newest, newest_nonce) = store.event_ends()?;
    let newest = Cursor { event: newest, nonce: newest_nonce };
    let hooks: Vec<Webhook> = hooks.into_iter().filter(|w| w.enabled).collect();
    let joined = matches!(Net::load(home), Net::Joined(_));
    let saved = read_cursor(&file);
    if joined || hooks.is_empty() || store.webhooks_sender()?.as_deref() != Some(me) {
        if saved != Some(newest) {
            write_cursor(&file, newest)?;
        }
        return Ok((Vec::new(), false));
    }
    let after = match saved {
        // From when the earliest webhook was added; `at` and `created_at` read the same way.
        None => {
            let since = hooks.iter().map(|w| w.created_at.as_str()).min().unwrap_or_default();
            let after = store.last_event_before(since)?;
            if let Some(nonce) = store.event_nonce(after)? {
                write_cursor(&file, Cursor { event: after, nonce })?;
            }
            Some(after)
        }
        Some(c) if c.event <= newest.event => match store.event_nonce(c.event)? {
            Some(nonce) if nonce == c.nonce => Some(c.event),
            // Dropped, as only the last `events_kept` are kept: send what is left.
            None if c.event < oldest => {
                let missed = oldest - c.event - 1;
                if missed > 0 {
                    eprintln!("fuda: webhooks may have missed {missed} events, dropped before they were sent");
                }
                Some(c.event)
            }
            // Another board, as after fuda sync replaced it.
            _ => None,
        },
        _ => None,
    };
    let Some(after) = after else {
        write_cursor(&file, newest)?;
        return Ok((Vec::new(), false));
    };
    let events = store.hook_events(after, BATCH)?;
    let mut out = Vec::new();
    for e in &events {
        let matching: Vec<&Webhook> = hooks.iter().filter(|w| wants(w, e)).collect();
        if matching.is_empty() {
            continue;
        }
        let body = payload(&store, e)?.to_string();
        out.extend(matching.into_iter().map(|w| delivery(w, &e.kind, delivery_id(e), body.clone())));
    }
    if let Some(last) = events.last() {
        write_cursor(&file, Cursor { event: last.id, nonce: last.nonce })?;
    }
    Ok((out, events.len() == BATCH))
}

/// Network errors, server errors and 429 are tried again; another answer would be the same.
fn retry(code: u16) -> bool {
    code == 429 || code >= 500
}

fn curl_args(d: &Delivery) -> Vec<String> {
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let mut args: Vec<String> = [
        "-sS",
        "--globoff",
        "--proto",
        "=http,https",
        "--max-time",
        "5",
        "-o",
        null,
        "-w",
        "%{http_code}",
        "-X",
        "POST",
        "-H",
        "Content-Type: application/json",
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();
    let mut header = |h: String| args.extend(["-H".into(), h]);
    header(format!("User-Agent: fuda/{}", env!("CARGO_PKG_VERSION")));
    header(format!("X-Fuda-Event: {}", d.kind));
    header(format!("X-Fuda-Delivery: {}", d.id));
    if let Some(s) = &d.signature {
        header(format!("X-Fuda-Signature: {s}"));
    }
    // The body comes on stdin, so neither it nor anything signed with the secret shows in `ps`.
    args.extend(["--data-binary".into(), "@-".into(), "--url".into(), d.url.clone()]);
    args
}

fn curl(d: &Delivery) -> Result<u16, String> {
    let mut child = Command::new("curl")
        .args(curl_args(d))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run curl: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        std::io::Write::write_all(&mut stdin, d.body.as_bytes()).map_err(|e| format!("cannot write to curl: {e}"))?;
    }
    let out = child.wait_with_output().map_err(|e| format!("curl failed: {e}"))?;
    curl_result(out.status.success(), &String::from_utf8_lossy(&out.stdout), &String::from_utf8_lossy(&out.stderr))
}

/// The HTTP status, only if curl got the whole answer. A curl error is a network error, even
/// with a status: the receiver may have sent its headers and then dropped the connection.
fn curl_result(ok: bool, stdout: &str, stderr: &str) -> Result<u16, String> {
    let code = stdout.trim().parse().unwrap_or(0);
    if !ok || code == 0 {
        let why = stderr.trim();
        return Err(if why.is_empty() { "curl failed".into() } else { why.to_string() });
    }
    Ok(code)
}

/// Sends a ping to webhook `id`, once, from any computer, and says the HTTP status.
pub async fn send_test(home: &Home, id: i64) -> Result<u16, String> {
    send_test_with(home, id, Arc::new(curl)).await
}

async fn send_test_with(home: &Home, id: i64, transport: Transport) -> Result<u16, String> {
    let home = home.clone();
    let run = move || {
        let store = home.store().map_err(|e| e.to_string())?;
        let w = store.webhook(id).map_err(|e| e.to_string())?;
        let at = store.now().map_err(|e| e.to_string())?;
        let body = json!({ "id": 0, "at": at, "kind": "ping", "webhook": w.id }).to_string();
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
        transport(&delivery(&w, "ping", format!("ping-{stamp}"), body))
    };
    tokio::task::spawn_blocking(run).await.map_err(|e| e.to_string())?
}

struct Attempt {
    delivery: Arc<Delivery>,
    /// Retries already used.
    tries: usize,
    due: Instant,
}

struct Sender {
    home: Home,
    /// This computer's name, as `webhooks_sender` would say it.
    me: String,
    transport: Transport,
    delays: [Duration; 3],
    stamp: Option<(u64, Option<[u8; 4]>)>,
    waiting: VecDeque<Attempt>,
    /// What each delivery got; none for a retry dropped as its webhook no longer wants it.
    sending: JoinSet<(Attempt, Option<Result<u16, String>>)>,
    /// The last failure to read the board, said once.
    said: Option<String>,
}

impl Sender {
    fn new(home: Home, me: String, transport: Transport, delays: [Duration; 3]) -> Self {
        Self { home, me, transport, delays, stamp: None, waiting: VecDeque::new(), sending: JoinSet::new(), said: None }
    }

    /// Reads the new events when the board changed, and queues their deliveries.
    async fn look(&mut self) {
        let stamp = self.home.db_stamp();
        if self.stamp == Some(stamp) {
            return;
        }
        let (home, me) = (self.home.clone(), self.me.clone());
        match tokio::task::spawn_blocking(move || collect(&home, &me)).await {
            Ok(Ok((deliveries, more))) => {
                self.stamp = if more { None } else { Some(stamp) };
                self.said = None;
                for d in deliveries {
                    self.queue(Attempt { delivery: Arc::new(d), tries: 0, due: Instant::now() });
                }
            }
            // As while fuda sync holds the board: tried again on the next check.
            Ok(Err(e)) => {
                let why = e.to_string();
                if self.said.as_ref() != Some(&why) {
                    eprintln!("fuda: cannot read the board for webhooks: {why}");
                    self.said = Some(why);
                }
            }
            Err(_) => {}
        }
    }

    fn queue(&mut self, a: Attempt) {
        self.waiting.push_back(a);
        while self.waiting.len() > QUEUE_MAX {
            if let Some(old) = self.waiting.pop_front() {
                let d = &old.delivery;
                eprintln!("fuda: too many webhook deliveries waiting; dropped event {} for {}", d.id, d.url);
            }
        }
    }

    /// Starts the deliveries that are due, a few at a time, off the runtime. A retry first checks
    /// that its webhook still wants it.
    fn start(&mut self) {
        let now = Instant::now();
        while self.sending.len() < AT_ONCE {
            let Some(i) = self.waiting.iter().position(|a| a.due <= now) else { break };
            let Some(a) = self.waiting.remove(i) else { break };
            let (transport, d) = (self.transport.clone(), a.delivery.clone());
            let (home, me, retry) = (self.home.clone(), self.me.clone(), a.tries > 0);
            self.sending.spawn(async move {
                let run = move || (!retry || still_wanted(&home, &me, &d)).then(|| transport(&d));
                let sent = tokio::task::spawn_blocking(run).await;
                (a, sent.unwrap_or_else(|e| Some(Err(e.to_string()))))
            });
        }
    }

    /// Queues a failed delivery again after its wait, or says it failed for good.
    fn done(&mut self, a: Attempt, sent: Option<Result<u16, String>>) {
        let Some(sent) = sent else { return };
        let (why, again) = match sent {
            Ok(code) if (200..300).contains(&code) => return,
            Ok(code) => (format!("HTTP {code}"), retry(code)),
            Err(why) => (why, true),
        };
        if again && a.tries < self.delays.len() {
            let due = Instant::now() + self.delays[a.tries];
            self.queue(Attempt { tries: a.tries + 1, due, ..a });
        } else {
            eprintln!("fuda: webhook {} failed for event {}: {why}", a.delivery.url, a.delivery.id);
        }
    }
}

/// Every 2 seconds, sends the board's new events to its webhooks, if this computer sends them.
pub async fn watch(home: Home, shutdown: CancellationToken) {
    let me = tokio::task::spawn_blocking(crate::home::hostname).await.unwrap_or_default();
    let mut sender = Sender::new(home, me, Arc::new(curl), RETRY_AFTER);
    let mut every = tokio::time::interval(WATCH_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = every.tick() => tokio::select! {
                _ = sender.look() => {}
                _ = shutdown.cancelled() => return,
            },
            Some(Ok((a, sent))) = sender.sending.join_next() => sender.done(a, sent),
        }
        sender.start();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::store::WebhookPatch;

    fn hook(kinds: &[&str], project_id: Option<i64>, status_to: Option<&str>) -> Webhook {
        Webhook {
            id: 1,
            url: "https://example.com/hook".into(),
            secret: String::new(),
            has_secret: false,
            kinds: kinds.iter().map(|k| k.to_string()).collect(),
            project: None,
            project_id,
            status_to: status_to.map(String::from),
            enabled: true,
            created_at: String::new(),
        }
    }

    fn event(kind: &str, project_id: i64, status_to: Option<&str>) -> HookEvent {
        HookEvent {
            id: 7,
            nonce: 1,
            at: "2026-11-28T10:00:00Z".into(),
            kind: kind.into(),
            task_id: 3,
            project_id,
            project: "api".into(),
            status_from: None,
            status_to: status_to.map(String::from),
            author: None,
        }
    }

    #[test]
    fn webhooks_get_only_the_events_they_want() {
        let moved = event("task.moved", 1, Some("review"));
        assert!(wants(&hook(&[], None, None), &moved));
        assert!(wants(&hook(&["task.moved", "comment.added"], None, None), &moved));
        assert!(!wants(&hook(&["comment.added"], None, None), &moved));
        assert!(wants(&hook(&[], Some(1), None), &moved));
        assert!(!wants(&hook(&[], Some(2), None), &moved));
        assert!(wants(&hook(&[], None, Some("review")), &moved));
        assert!(!wants(&hook(&[], None, Some("done")), &moved));
        assert!(wants(&hook(&[], None, Some("review")), &event("task.created", 1, Some("review"))));
        assert!(!wants(&hook(&[], None, Some("review")), &event("comment.added", 1, Some("review"))), "not arriving");
        assert!(!wants(&hook(&[], None, Some("review")), &event("task.updated", 1, Some("review"))));
        assert!(!wants(&Webhook { enabled: false, ..hook(&[], None, None) }, &moved));
        assert_eq!(delivery_id(&HookEvent { nonce: -1, ..moved }), "7-ffffffffffffffff");
    }

    #[test]
    fn the_signature_is_hmac_sha256() {
        // RFC 4231, test case 2.
        assert_eq!(
            sign("Jefe", b"what do ya want for nothing?"),
            "sha256=5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn a_delivery_has_its_headers_and_never_its_body_on_the_command_line() {
        let w = Webhook { secret: "s3cret".into(), ..hook(&[], None, None) };
        let d = delivery(&w, "task.moved", "12".into(), r#"{"id":12}"#.into());
        assert_eq!(d.signature.as_deref(), Some(sign("s3cret", br#"{"id":12}"#).as_str()));
        let args = curl_args(&d);
        let has = |pair: [&str; 2]| args.windows(2).any(|w| w[0] == pair[0] && w[1] == pair[1]);
        assert!(has(["--data-binary", "@-"]) && has(["--max-time", "5"]) && args.contains(&"--globoff".into()));
        assert!(has(["--url", "https://example.com/hook"]));
        for h in ["Content-Type: application/json", "X-Fuda-Event: task.moved", "X-Fuda-Delivery: 12"] {
            assert!(has(["-H", h]), "{h}");
        }
        assert!(args.iter().any(|a| a.starts_with("User-Agent: fuda/")));
        assert!(args.iter().any(|a| a.starts_with("X-Fuda-Signature: sha256=")));
        assert!(!args.iter().any(|a| a.contains("s3cret") || a.contains(r#"{"id":12}"#)));
        assert!(delivery(&hook(&[], None, None), "ping", "p".into(), "{}".into()).signature.is_none());
        assert!(retry(503) && retry(429) && !retry(404) && !retry(400));
    }

    #[test]
    fn a_curl_error_is_a_failure_even_with_a_status() {
        assert_eq!(curl_result(true, "204", ""), Ok(204));
        assert_eq!(curl_result(true, "404\n", ""), Ok(404));
        assert_eq!(
            curl_result(false, "200", "curl: (28) Operation timed out"),
            Err("curl: (28) Operation timed out".into())
        );
        assert_eq!(curl_result(false, "000", ""), Err("curl failed".into()));
        assert!(curl_result(true, "", "").is_err());
    }

    /// Records what it is asked to send; answers from `codes`, then 200.
    #[derive(Clone, Default)]
    struct Fake {
        sent: Arc<Mutex<Vec<Delivery>>>,
        codes: Arc<Mutex<VecDeque<u16>>>,
    }

    impl Fake {
        fn transport(&self) -> Transport {
            let me = self.clone();
            Arc::new(move |d: &Delivery| {
                me.sent.lock().unwrap().push(d.clone());
                Ok(me.codes.lock().unwrap().pop_front().unwrap_or(200))
            })
        }

        fn take(&self) -> Vec<Delivery> {
            std::mem::take(&mut *self.sent.lock().unwrap())
        }
    }

    fn board() -> (tempfile::TempDir, Home) {
        let tmp = tempfile::tempdir().unwrap();
        let home = Home::open(tmp.path().to_path_buf()).unwrap();
        (tmp, home)
    }

    #[test]
    fn a_retry_is_dropped_once_its_webhook_no_longer_wants_it() {
        let changes: [fn(&Store, i64); 4] = [
            |s, id| drop(s.update_webhook(id, WebhookPatch { enabled: Some(false), ..Default::default() })),
            |s, id| drop(s.update_webhook(id, WebhookPatch { secret: Some("other".into()), ..Default::default() })),
            |s, id| {
                drop(s.update_webhook(id, WebhookPatch { url: Some("https://b.example".into()), ..Default::default() }))
            },
            |s, _| s.set_webhooks_sender("linux").unwrap(),
        ];
        for (i, change) in changes.into_iter().enumerate() {
            let (_tmp, home) = board();
            let rt = runtime();
            let s = home.store().unwrap();
            let p = s.create_project("api", "", None).unwrap();
            add_hook(&home, WebhookPatch { secret: Some("s3cret".into()), ..Default::default() });
            let id = s.webhooks().unwrap()[0].id;
            let fake = Fake::default();
            let mut sender = sender(&home, &fake);
            settle(&rt, &mut sender);
            fake.codes.lock().unwrap().extend([503, 503]);
            s.create_task(p.id, "A", "").unwrap();
            rt.block_on(async {
                sender.look().await;
                sender.start();
                let (a, sent) = sender.sending.join_next().await.unwrap().unwrap();
                sender.done(a, sent);
            });
            assert_eq!((fake.take().len(), sender.waiting.len()), (1, 1), "failed once, retry waiting");
            change(&s, id);
            settle(&rt, &mut sender);
            assert!(fake.take().is_empty(), "change {i}: the retry isn't sent");
            assert!(sender.waiting.is_empty());
        }
    }

    fn sender(home: &Home, fake: &Fake) -> Sender {
        Sender::new(home.clone(), "mac".into(), fake.transport(), [Duration::ZERO; 3])
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
    }

    /// One check, then every delivery until none is left.
    fn settle(rt: &tokio::runtime::Runtime, s: &mut Sender) {
        rt.block_on(async {
            s.look().await;
            loop {
                s.start();
                match s.sending.join_next().await {
                    Some(done) => {
                        let (a, sent) = done.unwrap();
                        s.done(a, sent);
                    }
                    None if s.waiting.is_empty() => break,
                    None => {}
                }
            }
        });
    }

    fn add_hook(home: &Home, patch: WebhookPatch) {
        let url = Some("https://example.com/hook".into());
        home.store().unwrap().add_webhook(WebhookPatch { url, ..patch }, "mac").unwrap();
    }

    #[test]
    fn a_move_is_sent_once_and_never_again_after_a_restart() {
        let (_tmp, home) = board();
        let rt = runtime();
        let s = home.store().unwrap();
        let p = s.create_project("api", "", None).unwrap();
        let task = s.create_task(p.id, "Ship it", "").unwrap();
        s.conn_for_tests().execute("UPDATE events SET at = '2000-01-01T00:00:00Z'", []).unwrap();
        add_hook(&home, WebhookPatch { secret: Some("s3cret".into()), ..Default::default() });
        let fake = Fake::default();
        let mut first = sender(&home, &fake);
        settle(&rt, &mut first);
        assert!(fake.take().is_empty(), "the first run sends nothing from before");
        assert!(home.dir.join(FILE).exists());

        s.move_task(task.id, "doing", None).unwrap();
        settle(&rt, &mut first);
        let sent = fake.take();
        assert_eq!(sent.len(), 1);
        let d = &sent[0];
        assert_eq!((d.kind.as_str(), d.url.as_str()), ("task.moved", "https://example.com/hook"));
        assert_eq!(d.signature.as_deref(), Some(sign("s3cret", d.body.as_bytes()).as_str()));
        let body: Value = serde_json::from_str(&d.body).unwrap();
        let nonce = s.event_nonce(body["id"].as_i64().unwrap()).unwrap().unwrap();
        assert_eq!(d.id, format!("{}-{:x}", body["id"], nonce as u64));
        assert_eq!(body["kind"], "task.moved");
        assert_eq!((body["status_from"].as_str(), body["status_to"].as_str()), (Some("todo"), Some("doing")));
        assert_eq!(body["project"], "api");
        assert!(body["at"].is_string() && body["author"].is_null());
        let key = format!("api#{}", task.id);
        assert_eq!(body["task"], json!({ "id": task.id, "key": key, "title": "Ship it", "status": "doing" }));
        settle(&rt, &mut first);
        assert!(fake.take().is_empty(), "nothing new");

        let mut again = sender(&home, &fake);
        settle(&rt, &mut again);
        assert!(fake.take().is_empty(), "the saved place holds after a restart");

        s.delete_task(task.id).unwrap();
        settle(&rt, &mut again);
        let sent = fake.take();
        let body: Value = serde_json::from_str(&sent[0].body).unwrap();
        assert_eq!((body["kind"].as_str(), &body["task"]), (Some("task.deleted"), &json!({ "id": task.id })));
        assert_eq!(body["status_from"], "doing");
    }

    #[test]
    fn the_first_webhook_gets_what_changed_since_it_was_added() {
        let (_tmp, home) = board();
        let rt = runtime();
        let s = home.store().unwrap();
        let p = s.create_project("api", "", None).unwrap();
        s.create_task(p.id, "Before", "").unwrap();
        s.conn_for_tests().execute("UPDATE events SET at = '2000-01-01T00:00:00Z'", []).unwrap();
        add_hook(&home, WebhookPatch::default());
        // Before the first check.
        s.create_task(p.id, "After", "").unwrap();
        let fake = Fake::default();
        let mut sender = sender(&home, &fake);
        settle(&rt, &mut sender);
        let sent = fake.take();
        assert_eq!(sent.len(), 1);
        let body: Value = serde_json::from_str(&sent[0].body).unwrap();
        assert_eq!(body["task"]["title"], "After");
        settle(&rt, &mut sender);
        assert!(fake.take().is_empty());
    }

    #[test]
    fn filters_pick_the_deliveries() {
        let (_tmp, home) = board();
        let rt = runtime();
        let s = home.store().unwrap();
        let p = s.create_project("api", "", None).unwrap();
        let other = s.create_project("web", "", None).unwrap();
        add_hook(&home, WebhookPatch { status_to: Some("review".into()), ..Default::default() });
        add_hook(&home, WebhookPatch { project: Some("web".into()), ..Default::default() });
        let fake = Fake::default();
        let mut sender = sender(&home, &fake);
        settle(&rt, &mut sender);
        let t = s.create_task(p.id, "A", "").unwrap();
        s.move_task(t.id, "doing", None).unwrap();
        s.move_task(t.id, "review", None).unwrap();
        s.create_task(other.id, "B", "").unwrap();
        settle(&rt, &mut sender);
        // Sent side by side, so in no set order.
        let mut kinds: Vec<String> = fake.take().iter().map(|d| d.kind.clone()).collect();
        kinds.sort();
        assert_eq!(kinds, ["task.created", "task.moved"]);
    }

    #[test]
    fn only_the_sender_sends_and_never_a_board_that_joined() {
        let (_tmp, home) = board();
        let rt = runtime();
        let s = home.store().unwrap();
        let p = s.create_project("api", "", None).unwrap();
        add_hook(&home, WebhookPatch::default());
        s.set_webhooks_sender("linux").unwrap();
        let fake = Fake::default();
        let mut sender = sender(&home, &fake);
        settle(&rt, &mut sender);
        s.create_task(p.id, "A", "").unwrap();
        settle(&rt, &mut sender);
        assert!(fake.take().is_empty(), "another computer sends");
        assert_eq!(read_cursor(&home.dir.join(FILE)).unwrap().event, s.event_ends().unwrap().1, "keeps up");

        s.set_webhooks_sender("mac").unwrap();
        std::fs::write(home.dir.join(crate::share::FILE), "join http://192.168.1.2:4243\n").unwrap();
        settle(&rt, &mut sender);
        s.create_task(p.id, "B", "").unwrap();
        settle(&rt, &mut sender);
        assert!(fake.take().is_empty(), "the host sends");

        std::fs::remove_file(home.dir.join(crate::share::FILE)).unwrap();
        settle(&rt, &mut sender);
        assert!(fake.take().is_empty(), "starts from now, without what the host sent");
        s.create_task(p.id, "C", "").unwrap();
        settle(&rt, &mut sender);
        assert_eq!(fake.take().len(), 1);

        let id = s.webhooks().unwrap()[0].id;
        s.update_webhook(id, WebhookPatch { enabled: Some(false), ..Default::default() }).unwrap();
        s.create_task(p.id, "D", "").unwrap();
        settle(&rt, &mut sender);
        assert!(fake.take().is_empty(), "no webhook on");
    }

    #[test]
    fn a_failed_delivery_is_tried_again_unless_the_answer_wont_change() {
        let (_tmp, home) = board();
        let rt = runtime();
        let s = home.store().unwrap();
        let p = s.create_project("api", "", None).unwrap();
        add_hook(&home, WebhookPatch::default());
        let fake = Fake::default();
        let mut sender = sender(&home, &fake);
        settle(&rt, &mut sender);

        fake.codes.lock().unwrap().extend([503, 503]);
        s.create_task(p.id, "A", "").unwrap();
        settle(&rt, &mut sender);
        let sent = fake.take();
        assert_eq!(sent.len(), 3, "two failures, then it got through");
        assert!(sent.iter().all(|d| *d == sent[0]), "the same delivery each time");

        fake.codes.lock().unwrap().extend([404]);
        s.create_task(p.id, "B", "").unwrap();
        settle(&rt, &mut sender);
        assert_eq!(fake.take().len(), 1, "404 isn't tried again");

        fake.codes.lock().unwrap().extend([500; 5]);
        s.create_task(p.id, "C", "").unwrap();
        settle(&rt, &mut sender);
        assert_eq!(fake.take().len(), 4, "the first attempt and three retries");
    }

    #[test]
    fn a_board_replaced_or_past_its_kept_events_doesnt_replay() {
        let (_tmp, home) = board();
        let rt = runtime();
        let s = home.store().unwrap();
        let p = s.create_project("api", "", None).unwrap();
        add_hook(&home, WebhookPatch::default());
        let fake = Fake::default();
        let mut sender = sender(&home, &fake);
        settle(&rt, &mut sender);
        s.create_task(p.id, "A", "").unwrap();
        s.create_task(p.id, "A2", "").unwrap();

        // Another board's cursor: its event has another nonce here.
        let (_, newest, nonce) = s.event_ends().unwrap();
        write_cursor(&home.dir.join(FILE), Cursor { event: newest - 1, nonce: nonce ^ 1 }).unwrap();
        settle(&rt, &mut sender);
        assert!(fake.take().is_empty());
        assert_eq!(read_cursor(&home.dir.join(FILE)), Some(Cursor { event: newest, nonce }));

        // Further than this board has gone.
        write_cursor(&home.dir.join(FILE), Cursor { event: newest + 5, nonce }).unwrap();
        s.create_task(p.id, "B", "").unwrap();
        settle(&rt, &mut sender);
        assert!(fake.take().is_empty());

        // Its event was dropped, but newer ones are still kept: those are sent.
        let (_, newest, _) = s.event_ends().unwrap();
        s.conn_for_tests().execute("DELETE FROM events WHERE id <= ?1", [newest]).unwrap();
        for title in ["C", "D"] {
            s.create_task(p.id, title, "").unwrap();
        }
        settle(&rt, &mut sender);
        assert_eq!(fake.take().len(), 2);
    }

    #[test]
    fn a_full_batch_reads_on_without_a_change() {
        let (_tmp, home) = board();
        let rt = runtime();
        let s = home.store().unwrap();
        let p = s.create_project("api", "", None).unwrap();
        add_hook(&home, WebhookPatch { kinds: Some("comment.added".into()), ..Default::default() });
        let fake = Fake::default();
        let mut sender = sender(&home, &fake);
        settle(&rt, &mut sender);
        for i in 0..BATCH + 5 {
            s.create_task(p.id, &format!("T{i}"), "").unwrap();
        }
        settle(&rt, &mut sender);
        settle(&rt, &mut sender);
        settle(&rt, &mut sender);
        assert!(fake.take().is_empty(), "no comments");
        assert_eq!(read_cursor(&home.dir.join(FILE)).unwrap().event, s.event_ends().unwrap().1);
    }

    #[test]
    fn a_test_sends_a_ping_from_any_computer() {
        let (_tmp, home) = board();
        add_hook(&home, WebhookPatch { secret: Some("s3cret".into()), ..Default::default() });
        home.store().unwrap().set_webhooks_sender("linux").unwrap();
        let fake = Fake::default();
        let id = home.store().unwrap().webhooks().unwrap()[0].id;
        let code = runtime().block_on(send_test_with(&home, id, fake.transport()));
        assert_eq!(code, Ok(200));
        let sent = fake.take();
        assert_eq!(sent[0].kind, "ping");
        assert_eq!(sent[0].signature.as_deref(), Some(sign("s3cret", sent[0].body.as_bytes()).as_str()));
        let body: Value = serde_json::from_str(&sent[0].body).unwrap();
        assert_eq!((body["kind"].as_str(), body["webhook"].as_i64()), (Some("ping"), Some(id)));
        assert!(runtime().block_on(send_test_with(&home, id + 1, fake.transport())).is_err());
    }
}
