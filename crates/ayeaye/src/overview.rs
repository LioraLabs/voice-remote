//! The overview endpoint's effectful half: the pane list, each pane's
//! transcript tail, and each pane's screen, gathered and handed to the core.
//!
//! What any of it *means* — which state wins, which pane sorts first, what
//! the body says — is `ayeaye_core::overview`'s. This module is the reading:
//! one `list-panes`, then per pane the session resolution, a bounded tail of
//! its transcript, and one `capture-pane` for the prompt. That is the
//! daemon's own cost per poll, and `Agents::behind` was put on the blocking
//! pool in advance of exactly this caller.

use std::collections::BTreeMap;
use std::future::Future;
use std::io::Read;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use tokio::sync::mpsc;

use ayeaye_core::overview::{self, Card};
use ayeaye_core::prompt;
use ayeaye_core::session::Session;
use ayeaye_core::session::status::{self, Status, TAIL_BYTES};
use ayeaye_core::tmux::Pane;
use ayeaye_core::transcript::PING;

use crate::config::Settings;
use crate::swap::Swap;
use crate::tmux::Trouble;

/// A pane's cached summary, keyed by qualified pane id, alongside the
/// [`ayeaye_core::notify::Key`] that produced it — the same identity the
/// notification watcher dedups a pane's state on. For a blocked pane the key
/// carries the question, so a fresh prompt is a cache miss; for a waiting
/// pane the key is the state alone — a waiting pane's last words play no
/// part in it, so a pane whose last words change while it stays waiting
/// keeps its cached sentence, exactly as the notification watcher stays
/// silent for it.
pub type SummaryCache = BTreeMap<String, (ayeaye_core::notify::Key, String)>;

/// How long a summary gets to answer before the template takes over.
///
/// A summary that is not ready quickly is not worth waiting for while
/// driving; the abandoned request still warms llama-swap for the next
/// prompt.
pub const SUMMARY_LIMIT: Duration = Duration::from_secs(10);

/// Something that can turn a system and user turn into one summarising
/// sentence.
///
/// `impl Future + Send` rather than `async fn`, for the same reason
/// `crate::dictate::Speech`/`Cleanup` are: this is awaited inside an axum
/// handler, and a bare `async fn` in a trait promises nothing about the
/// future being sendable.
pub trait Summaries {
    /// Ask the named model to answer `user` under `system`.
    fn summarize(
        &self,
        model: &str,
        system: &str,
        user: &str,
    ) -> impl Future<Output = Result<String, String>> + Send;
}

impl Summaries for Swap {
    async fn summarize(&self, model: &str, system: &str, user: &str) -> Result<String, String> {
        Swap::complete(self, model, system, user, ayeaye_core::summary::MAX_TOKENS)
            .await
            .map_err(|why| why.to_string())
    }
}

/// Fill in `card.summary` for every announceable card in `cards`, reusing
/// [`cache`] where the pane's identity — its qualified id plus the
/// [`ayeaye_core::notify::Key`] the notification watcher would compute for it
/// — has not changed since the last sweep.
///
/// **The board never waits on a model.** A pane not in
/// `ayeaye_core::summary::announceable` state never touches `backend` and
/// never keeps a cache entry: idle panes cost nothing. A cache miss settles
/// on the template immediately — no candidate, `ayeaye_core::summary::settle`
/// with `None` — and inserts it into `cache` before `backend` is ever asked
/// anything; only then, if `model` is configured, does one [`fill`] get
/// spawned in the background to try for a better sentence. The insert
/// happening *before* the spawn is the whole of the single-flight: any other
/// sweep that meets the same (pane, key) before that fill lands finds the
/// template already cached and spawns nothing of its own. No in-flight set,
/// no extra state — the cache entry itself is the flag.
///
/// The consequence is deliberate: the first poll to see a new prompt serves
/// the template, and the model's better sentence — if one lands within
/// [`SUMMARY_LIMIT`] — only shows up on a later poll once its `fill`
/// finishes. A summary that is not ready quickly is not worth waiting for
/// while driving.
///
/// Entries for panes no longer in `cards` at all are pruned, so a pane id
/// that comes back later starts fresh.
pub async fn summarize<B: Summaries + Clone + Send + Sync + 'static>(
    backend: &B,
    model: Option<&str>,
    cards: &mut [Card],
    cache: &Arc<Mutex<SummaryCache>>,
) {
    let mut live = std::collections::BTreeSet::new();
    for card in cards.iter_mut() {
        let id = card.pane.id.qualified();
        live.insert(id.clone());
        let key = if ayeaye_core::summary::announceable(card) {
            ayeaye_core::notify::key(card)
        } else {
            None
        };
        let Some(key) = key else {
            // Not announceable, or announceable with no key (a plain shell
            // carries no state at all — a blocked one does have a key, so
            // this arm is only ever reached by the former): no summary, and
            // no stale entry survives for this pane.
            cache
                .lock()
                .unwrap_or_else(|held| held.into_inner())
                .remove(&id);
            continue;
        };
        let cached = cache
            .lock()
            .unwrap_or_else(|held| held.into_inner())
            .get(&id)
            .filter(|(cached_key, _)| *cached_key == key)
            .map(|(_, sentence)| sentence.clone());
        if let Some(sentence) = cached {
            card.summary = Some(sentence);
            continue;
        }
        // A cache miss settles on the template and is inserted before the
        // model is ever asked anything — the request path never awaits the
        // backend at all. The insert is what makes this single-flight: a
        // concurrent or later sweep hitting the same (pane, key) sees this
        // entry and never spawns a second fill for it.
        let settled = ayeaye_core::summary::settle(card, None);
        cache
            .lock()
            .unwrap_or_else(|held| held.into_inner())
            .insert(id.clone(), (key.clone(), settled.clone()));
        card.summary = Some(settled);
        if let Some(model) = model {
            tokio::spawn(fill(
                backend.clone(),
                model.to_string(),
                card.clone(),
                id,
                key,
                Arc::clone(cache),
            ));
        }
    }
    cache
        .lock()
        .unwrap_or_else(|held| held.into_inner())
        .retain(|id, _| live.contains(id));
}

/// The background half of a cache miss: ask `backend` for a better sentence
/// than the template already sitting in `cache`, and replace it if the wait
/// was worth it.
///
/// Spawned exactly once per miss, right after [`summarize`] inserts the
/// template — never called from the request path. Runs the same
/// [`SUMMARY_LIMIT`] the old inline call did, but off in the background where
/// a slow or hung model costs nothing but this task.
///
/// On an answer, `ayeaye_core::summary::settle(&card, Some(&answer))` decides
/// whether it is safe to read aloud — a rejected candidate settles right back
/// onto the template, same as it always did. The replacement only lands if
/// `cache` still holds `key` for `id`: a newer prompt arriving while this was
/// in flight means a newer entry is already there, and this stale answer is
/// dropped rather than clobbering it.
///
/// On a timeout or an error, `cache` is left exactly as `summarize` set it —
/// the template — and this (pane, key) is deliberately never retried.
///
/// ponytail: one transient model hiccup downgrades that pane's summary to
/// the template until the prompt changes, with no way back short of a new
/// prompt. Upgrade path, if that turns out to matter: an age or a retry
/// budget on cache entries.
pub(crate) async fn fill<B: Summaries + Send + 'static>(
    backend: B,
    model: String,
    card: Card,
    id: String,
    key: ayeaye_core::notify::Key,
    cache: Arc<Mutex<SummaryCache>>,
) {
    let user = ayeaye_core::summary::briefing(&card);
    let candidate = tokio::time::timeout(
        SUMMARY_LIMIT,
        backend.summarize(&model, ayeaye_core::summary::SYSTEM_PROMPT, &user),
    )
    .await
    .ok()
    .and_then(Result::ok);
    let Some(candidate) = candidate else {
        return;
    };
    let settled = ayeaye_core::summary::settle(&card, Some(&candidate));
    let mut cache = cache.lock().unwrap_or_else(|held| held.into_inner());
    if cache.get(&id).is_some_and(|(cached_key, _)| *cached_key == key) {
        cache.insert(id, (key, settled));
    }
}

/// How often the overview stream takes a fresh snapshot.
pub const POLL: Duration = Duration::from_secs(1);

/// At most this many snapshots wait for a client that has stopped reading.
const IN_FLIGHT: usize = 16;

/// The `/api/overview` body.
///
/// A tmux that could not be asked is an empty list *carrying the reason*, at
/// 200 — the same shape `/api/panes` answers with, and for the same reason:
/// the panel polls this and has to keep rendering, and what it must never do
/// is show an empty board that means "nothing needs you" when the truth is
/// "I could not look".
pub async fn body(settings: &Settings, hub: &crate::hub::Hub) -> String {
    let here = settings.peers.here().name();
    // The one capability probe, cached behind its TTL — the daemon reads
    // `voice_available()` here for the same field, and a second probe would
    // be a second answer to disagree with `/api/voice`.
    let capability = settings.voice.probe().await;
    let voice = capability.ok();
    // Resolved once at startup into `Settings.notify_states` — the same
    // value the watcher's own sweep acts on, so this can never answer with a
    // set of states the watcher would disagree with.
    let notify = &settings.notify_states;
    match cards(settings).await {
        Ok(mut cards) => {
            let model = capability
                .cleanup
                .as_deref()
                .filter(|_| capability.cleanup_ready);
            // Cloned rather than borrowed: a cache miss spawns a fill that
            // outlives this request, and it needs a backend of its own to
            // carry into that background task.
            let backend = settings.voice.backend().clone();
            summarize(&backend, model, &mut cards, &settings.summaries).await;
            overview::merge(
                &overview::body(here, &cards, voice, notify, None),
                &hub.hosts(),
            )
        }
        Err(trouble) => {
            eprintln!("ayeaye: {trouble}");
            overview::merge(
                &overview::body(here, &[], voice, notify, Some(&trouble.to_string())),
                &hub.hosts(),
            )
        }
    }
}

/// The overview's snapshots, followed by changed snapshots and heartbeats.
///
/// Each data frame is exactly [`body`]'s JSON rather than a second shape for
/// the same cards. The bounded channel is also the disconnect story: dropping
/// the response drops its receiver, and the next poll ends this task.
pub fn frames(settings: Arc<Settings>, hub: Arc<crate::hub::Hub>) -> Frames {
    let (sender, receiver) = mpsc::channel(IN_FLIGHT);
    tokio::spawn(event_tail(
        move || {
            let settings = Arc::clone(&settings);
            let hub = Arc::clone(&hub);
            async move { body(&settings, &hub).await }
        },
        POLL,
        None,
        sender,
    ));
    Frames(receiver)
}

/// The stream `Body::from_stream` is handed: snapshot frames until disconnect.
pub struct Frames(mpsc::Receiver<String>);

impl futures_core::Stream for Frames {
    type Item = Result<String, std::convert::Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx).map(|frame| frame.map(Ok))
    }
}

impl Frames {
    /// The next frame, for a direct producer test.
    pub async fn next(&mut self) -> Option<String> {
        self.0.recv().await
    }
}

#[cfg(test)]
pub(crate) fn test_frames(receiver: mpsc::Receiver<String>) -> Frames {
    Frames(receiver)
}

/// Poll snapshots and send only changes after the first one.
async fn event_tail<F, Fut>(
    mut snapshot: F,
    poll: Duration,
    stop_after: Option<u32>,
    sender: mpsc::Sender<String>,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = String>,
{
    let Some(mut previous) = wait_snapshot(snapshot(), poll, &sender).await else {
        return;
    };
    if sender
        .send(overview::snapshot_event(&previous))
        .await
        .is_err()
    {
        return;
    }

    let mut polls = 0;
    while stop_after.is_none_or(|limit| polls < limit) {
        if sender.is_closed() {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(poll) => {}
            _ = sender.closed() => return,
        }
        let Some(next) = wait_snapshot(snapshot(), poll, &sender).await else {
            return;
        };
        let frame = overview::next_event(&mut previous, next);
        if sender.send(frame).await.is_err() {
            return;
        }
        polls += 1;
    }
}

/// Await one sequential snapshot, keeping its SSE connection alive meanwhile.
async fn wait_snapshot<Fut>(
    snapshot: Fut,
    poll: Duration,
    sender: &mpsc::Sender<String>,
) -> Option<String>
where
    Fut: Future<Output = String>,
{
    tokio::pin!(snapshot);
    loop {
        tokio::select! {
            body = &mut snapshot => return Some(body),
            _ = sender.closed() => return None,
            _ = tokio::time::sleep(poll) => {
                sender.send(PING.to_string()).await.ok()?;
            }
        }
    }
}

/// Every pane's card, ordered so the ones needing you come first.
///
/// Public to the crate for the notification watcher, which sweeps the same
/// board on a clock: one assembly means the panel and the notifier cannot
/// disagree about what a pane is doing.
pub(crate) async fn cards(settings: &Settings) -> Result<Vec<Card>, Trouble> {
    let here = settings.peers.here().name();
    let panes = settings.tmux.panes(here).await?;
    let mut cards = Vec::with_capacity(panes.len());
    for pane in panes {
        cards.push(card(settings, pane).await);
    }
    overview::order(&mut cards);
    Ok(cards)
}

/// One pane's three answers, gathered.
async fn card(settings: &Settings, pane: Pane) -> Card {
    let session = match settings.agents.behind(&settings.tmux, &pane).await {
        Some(found) => {
            let status = classified(&found).await;
            Some((found.kind, found.id, status))
        }
        None => None,
    };
    // Checked for every pane, not just resolved agents: anything can stop to
    // ask. A capture that failed is no prompt rather than a refusal — the
    // daemon's answer too — and the pane's own state still says what the
    // transcript knows.
    let prompt = match settings.tmux.capture(&pane).await {
        Ok(screen) => prompt::read(&screen),
        Err(trouble) => {
            eprintln!("ayeaye: {trouble}");
            None
        }
    };
    Card::of(pane, session, prompt)
}

/// One session's status, off the tail of its transcript.
///
/// On the blocking pool: the read is file IO and the classification walks up
/// to [`TAIL_BYTES`] of text, and this runs once per agent pane per poll.
async fn classified(session: &Session) -> Status {
    let path = session.path.clone();
    let kind = session.kind;
    tokio::task::spawn_blocking(move || match tail(&path, TAIL_BYTES) {
        Some((chunk, touched)) => status::classify(&chunk, kind, now(), touched),
        // The spec's third state: a transcript that could not be read is
        // `gone`, distinct from working and from blocked, because rendering
        // "could not read" as "fine" is the failure this app exists to
        // prevent.
        None => Status::gone(),
    })
    .await
    .unwrap_or_else(|_| Status::gone())
}

/// The last `tail_bytes` of a file as text, and the file's mtime.
///
/// A tail that starts mid-file discards its partial first line, as the
/// daemon's `fh.readline()` does after the seek: half a JSON line parses as
/// nothing and must not cost the line it collided with. Lossily decoded, so
/// one odd byte in one agent's file costs that byte rather than the whole
/// answer. `None` is "could not read", never an error.
fn tail(path: &str, tail_bytes: u64) -> Option<(String, f64)> {
    use std::io::{BufRead, BufReader, Seek, SeekFrom};

    let meta = std::fs::metadata(path).ok()?;
    let size = meta.len();
    let touched = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs_f64();
    let mut file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    if size > tail_bytes {
        file.seek(SeekFrom::Start(size - tail_bytes)).ok()?;
        let mut reader = BufReader::new(file);
        let mut partial = Vec::new();
        reader.read_until(b'\n', &mut partial).ok()?;
        reader.read_to_end(&mut bytes).ok()?;
    } else {
        file.read_to_end(&mut bytes).ok()?;
    }
    Some((String::from_utf8_lossy(&bytes).into_owned(), touched))
}

/// The clock, as the seconds `classify` compares stamps against.
fn now() -> f64 {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs_f64())
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::{Frames, event_tail, tail};
    use ayeaye_core::session::Kind;
    use ayeaye_core::session::status::{State, Status, classify};
    use ayeaye_core::transcript::PING;
    use std::collections::VecDeque;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// A transcript of one's own, cleaned up on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn holding(what: &str, text: &str) -> Scratch {
            let path = std::env::temp_dir().join(format!(
                "ayeaye-overview-{}-{what}.jsonl",
                std::process::id()
            ));
            fs::write(&path, text).expect("a scratch transcript");
            Scratch(path)
        }

        fn path(&self) -> &str {
            self.0.to_str().expect("a utf-8 temp path")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn said(kind: &str, text: &str) -> String {
        format!(
            r#"{{"type":"{kind}","timestamp":"2026-03-04T09:00:00.000Z","message":{{"role":"{kind}","content":[{{"type":"text","text":"{text}"}}]}}}}"#
        )
    }

    // AYEAYE-49 — a small file is read whole, and its mtime rides along for
    // the stampless case.
    #[test]
    fn a_small_file_is_read_whole() {
        let scratch = Scratch::holding("whole", "line one\nline two\n");
        let (chunk, touched) = tail(scratch.path(), 200_000).expect("a readable file");
        assert_eq!(chunk, "line one\nline two\n");
        assert!(touched > 0.0, "the mtime came along");
    }

    // AYEAYE-49 — a tail that starts mid-file discards its partial first
    // line: half a JSON line parses as nothing and must not cost the line it
    // collided with.
    #[test]
    fn a_tail_discards_its_partial_first_line() {
        let mut text = String::new();
        for index in 0..100 {
            text.push_str(&format!(
                "line number {index:03} padded out {}\n",
                "x".repeat(40)
            ));
        }
        let scratch = Scratch::holding("partial", &text);
        let (chunk, _) = tail(scratch.path(), 1_000).expect("a readable file");
        assert!(chunk.len() < 1_000);
        assert!(
            chunk.starts_with("line number "),
            "the chunk starts at a line start: {:?}",
            &chunk[..40]
        );
        assert!(chunk.ends_with(&format!("line number 099 padded out {}\n", "x".repeat(40))));
    }

    // AYEAYE-49 — the spec's third state: a transcript that is not there is
    // "could not read", never an empty transcript that would classify as a
    // fine, waiting session.
    #[test]
    fn a_transcript_that_is_gone_is_gone() {
        assert_eq!(tail("/nonexistent/ayeaye/transcript.jsonl", 200_000), None);
        assert_eq!(Status::gone().state, State::Gone);
    }

    // AYEAYE-49 — the tail is the horizon, deliberately: a launch old enough
    // to have scrolled out of it is forgotten, and a session busy enough to
    // push it out is not one sitting still waiting for an answer.
    // Transcribed from session_state.py's tail_bytes=2000 case.
    #[test]
    fn a_launch_that_scrolled_out_of_the_tail_is_forgotten() {
        let mut lines = vec![format!(
            r#"{{"type":"assistant","timestamp":"2026-03-04T09:00:00.000Z","message":{{"role":"assistant","content":[{{"type":"tool_use","id":"toolu_A","name":"Agent","input":{{}}}}]}}}}"#
        )];
        for index in 0..200 {
            lines.push(said(
                "assistant",
                &format!("line {index} {}", "x".repeat(200)),
            ));
        }
        let scratch = Scratch::holding("horizon", &(lines.join("\n") + "\n"));
        let (chunk, touched) = tail(scratch.path(), 2_000).expect("a readable file");
        let got = classify(&chunk, Kind::Claude, touched + 60.0, touched);
        assert_eq!(
            got.state,
            State::Waiting,
            "the launch is out of the horizon"
        );
    }

    async fn next(frames: &mut Frames, waiting_for: &str) -> String {
        tokio::time::timeout(Duration::from_secs(10), frames.next())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {waiting_for}"))
            .unwrap_or_else(|| panic!("the stream ended waiting for {waiting_for}"))
    }

    // AYEAYE-103 — one payload shape: a snapshot event's data is the overview
    // body itself. A changed pane or prompt becomes the next snapshot within a
    // poll; silence becomes a comment heartbeat.
    #[tokio::test]
    async fn snapshots_change_and_quiet_intervals_heartbeat() {
        let snapshots = Arc::new(Mutex::new(VecDeque::from([
            r#"{"host":"desktop","panes":[],"voice":false}"#.to_string(),
            r#"{"host":"desktop","panes":[{"id":"desktop/%1"}],"voice":false}"#.to_string(),
            r#"{"host":"desktop","panes":[{"id":"desktop/%1"}],"voice":false}"#.to_string(),
        ])));
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        let task = tokio::spawn(event_tail(
            move || {
                std::future::ready(
                    snapshots
                        .lock()
                        .unwrap_or_else(|held| held.into_inner())
                        .pop_front()
                        .expect("a snapshot for every poll"),
                )
            },
            Duration::from_millis(1),
            Some(2),
            sender,
        ));
        let mut frames = Frames(receiver);

        assert_eq!(
            next(&mut frames, "the initial snapshot").await,
            "event: snapshot\ndata: {\"host\":\"desktop\",\"panes\":[],\"voice\":false}\n\n"
        );
        assert_eq!(
            next(&mut frames, "the changed snapshot").await,
            "event: snapshot\ndata: {\"host\":\"desktop\",\"panes\":[{\"id\":\"desktop/%1\"}],\"voice\":false}\n\n"
        );
        assert_eq!(next(&mut frames, "the heartbeat").await, PING);
        assert_eq!(frames.next().await, None, "the test tail stopped");
        task.await.expect("the tail did not panic");
    }

    #[tokio::test]
    async fn a_slow_snapshot_heartbeats_before_it_arrives() {
        let (ready, waiting) = tokio::sync::oneshot::channel();
        let waiting = Arc::new(Mutex::new(Some(waiting)));
        let (sender, receiver) = tokio::sync::mpsc::channel(4);
        let task = tokio::spawn(event_tail(
            move || {
                let waiting = Arc::clone(&waiting);
                async move {
                    let waiting = waiting
                        .lock()
                        .unwrap_or_else(|held| held.into_inner())
                        .take()
                        .expect("the one slow snapshot");
                    waiting.await.expect("the snapshot arrives")
                }
            },
            Duration::from_millis(1),
            Some(0),
            sender,
        ));
        let mut frames = Frames(receiver);

        assert_eq!(next(&mut frames, "the slow snapshot heartbeat").await, PING);
        ready
            .send(r#"{"host":"desktop","panes":[],"voice":false}"#.to_string())
            .expect("the snapshot is still pending");
        assert_eq!(
            next(&mut frames, "the slow snapshot").await,
            "event: snapshot\ndata: {\"host\":\"desktop\",\"panes\":[],\"voice\":false}\n\n"
        );
        assert_eq!(frames.next().await, None, "the test tail stopped");
        task.await.expect("the tail did not panic");
    }

    // AYEAYE-103 — dropping the response body closes the receiver even while
    // a snapshot is pending, so the producer cannot outlive its client.
    #[tokio::test]
    async fn a_disconnected_client_ends_the_overview_tail() {
        let (_ready, waiting) = tokio::sync::oneshot::channel();
        let waiting = Arc::new(Mutex::new(Some(waiting)));
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        let task = tokio::spawn(event_tail(
            move || {
                let waiting = Arc::clone(&waiting);
                async move {
                    let waiting = waiting
                        .lock()
                        .unwrap_or_else(|held| held.into_inner())
                        .take()
                        .expect("the one pending snapshot");
                    waiting.await.expect("the snapshot is never needed")
                }
            },
            Duration::from_secs(1),
            None,
            sender,
        ));
        drop(receiver);
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("the disconnected tail must end")
            .expect("the tail returns without panicking");
    }
}

#[cfg(test)]
mod summarize_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use ayeaye_core::notify;
    use ayeaye_core::overview::Card;
    use ayeaye_core::peer::{HostName, PaneId};
    use ayeaye_core::prompt::{Choice, Prompt};
    use ayeaye_core::session::Kind;
    use ayeaye_core::session::status::{State, Status};
    use ayeaye_core::summary::template;
    use ayeaye_core::tmux::Pane;

    use super::{SUMMARY_LIMIT, SummaryCache, Summaries, fill, summarize};

    /// What one `summarize` call answers with.
    enum Reply {
        Answer(String),
        Fail(String),
        /// Never resolves on its own — only [`SUMMARY_LIMIT`] moves it along.
        Hang,
    }

    /// A backend that counts its calls and answers however a test says,
    /// standing in for `crate::swap::Swap` so a test never starts a model.
    ///
    /// `Clone`, backed by `Arc`s rather than deriving it over bare fields: a
    /// clone has to share the same counter and reply with the original, since
    /// [`summarize`] clones the backend it is handed before spawning a
    /// [`fill`] with its own copy.
    #[derive(Clone)]
    struct FakeBackend {
        calls: Arc<AtomicUsize>,
        reply: Arc<Mutex<Reply>>,
    }

    impl FakeBackend {
        fn new(reply: Reply) -> FakeBackend {
            FakeBackend {
                calls: Arc::new(AtomicUsize::new(0)),
                reply: Arc::new(Mutex::new(reply)),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn set_reply(&self, reply: Reply) {
            *self.reply.lock().unwrap_or_else(|held| held.into_inner()) = reply;
        }
    }

    impl Summaries for FakeBackend {
        async fn summarize(
            &self,
            _model: &str,
            _system: &str,
            _user: &str,
        ) -> Result<String, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            // Read the reply and drop the guard before ever awaiting: a
            // `MutexGuard` held across an await point is not `Send`, and
            // `fill` awaits this future inside a `tokio::time::timeout` that
            // needs it to be.
            let answer = {
                let reply = self.reply.lock().unwrap_or_else(|held| held.into_inner());
                match &*reply {
                    Reply::Answer(text) => Some(Ok(text.clone())),
                    Reply::Fail(why) => Some(Err(why.clone())),
                    Reply::Hang => None,
                }
            };
            match answer {
                Some(result) => result,
                None => std::future::pending().await,
            }
        }
    }

    fn pane(id: &str) -> Pane {
        Pane {
            id: PaneId::new(HostName::new("desktop").expect("a host"), id).expect("a pane id"),
            session: "cook".to_string(),
            window: "1".to_string(),
            name: "cook".to_string(),
            cmd: "claude".to_string(),
            active: false,
        }
    }

    fn question(text: &str) -> Prompt {
        Prompt {
            question: text.to_string(),
            options: vec![Choice {
                key: "1".to_string(),
                label: "Yes".to_string(),
            }],
        }
    }

    fn status(state: State) -> Status {
        Status {
            state,
            age: Some(1),
            last: String::new(),
        }
    }

    /// A pane stopped on a question.
    fn blocked(id: &str, asked: &str) -> Card {
        Card::of(
            pane(id),
            Some((
                Kind::Claude,
                "abcd1234".to_string(),
                status(State::Working),
            )),
            Some(question(asked)),
        )
    }

    /// A pane still working — announceable is false, so it never reaches the
    /// backend.
    fn working(id: &str) -> Card {
        Card::of(
            pane(id),
            Some((
                Kind::Claude,
                "abcd1234".to_string(),
                status(State::Working),
            )),
            None,
        )
    }

    /// A plain shell, with no session at all.
    fn shell(id: &str) -> Card {
        Card::of(pane(id), None, None)
    }

    fn cache() -> Arc<Mutex<SummaryCache>> {
        Arc::new(Mutex::new(SummaryCache::new()))
    }

    /// This card's key, for a test that has to insert or check a cache entry
    /// directly rather than through [`summarize`].
    fn key_of(card: &Card) -> notify::Key {
        notify::key(card).expect("a blocked or waiting card has a key")
    }

    fn stored(cache: &Arc<Mutex<SummaryCache>>, id: &str) -> Option<(notify::Key, String)> {
        cache
            .lock()
            .unwrap_or_else(|held| held.into_inner())
            .get(id)
            .cloned()
    }

    #[tokio::test]
    async fn idle_and_working_panes_are_never_summarized() {
        let fake = FakeBackend::new(Reply::Answer("should never be seen".to_string()));
        let cache = cache();
        let mut cards = vec![working("%1"), shell("%2")];
        summarize(&fake, Some("cleanup-model"), &mut cards, &cache).await;
        assert_eq!(fake.calls(), 0, "an idle board must never reach the model");
        assert!(cards.iter().all(|card| card.summary.is_none()));
    }

    // The request path never awaits the backend: a miss serves
    // the template immediately, and that same template is what's in the
    // cache the instant `summarize` returns, before any fill has had a
    // chance to run.
    #[tokio::test]
    async fn a_cache_miss_serves_the_template_immediately_and_caches_it_before_any_fill_runs() {
        let fake = FakeBackend::new(Reply::Answer(
            "claude in cook:1 is asking about the merge strategy.".to_string(),
        ));
        let cache = cache();
        let card = blocked("%1", "Merge now?");
        let id = card.pane.id.qualified();
        let expected = template(&card);

        let mut cards = vec![card];
        summarize(&fake, Some("cleanup-model"), &mut cards, &cache).await;

        assert_eq!(
            cards[0].summary.as_deref(),
            Some(expected.as_str()),
            "the board never waits on a model"
        );
        assert_eq!(
            stored(&cache, &id).map(|(_, sentence)| sentence),
            Some(expected),
            "the template is cached before the model is ever asked"
        );

        // Only after letting the spawned fill actually run does the backend
        // see a call.
        tokio::task::yield_now().await;
        assert_eq!(fake.calls(), 1, "exactly one fill was spawned for the miss");
    }

    #[tokio::test]
    async fn a_successful_fill_replaces_the_cache_and_a_following_sweep_reuses_it() {
        let fake = FakeBackend::new(Reply::Answer(
            "claude in cook:1 is asking about the merge strategy.".to_string(),
        ));
        let cache = cache();

        let mut first = vec![blocked("%1", "Merge now?")];
        summarize(&fake, Some("cleanup-model"), &mut first, &cache).await;
        // Let the fill spawned by that miss run to completion.
        tokio::task::yield_now().await;
        assert_eq!(fake.calls(), 1);

        let mut second = vec![blocked("%1", "Merge now?")];
        summarize(&fake, Some("cleanup-model"), &mut second, &cache).await;
        assert_eq!(
            second[0].summary.as_deref(),
            Some("claude in cook:1 is asking about the merge strategy.")
        );
        assert_eq!(
            fake.calls(),
            1,
            "the fill's answer is what the cache serves now, with no new call"
        );
    }

    // `fill`'s own semantics, driven directly rather than through
    // `summarize`, so success, staleness, timeout and error are each provable
    // without racing a spawned task against the assertions.
    #[tokio::test]
    async fn a_stale_fill_is_dropped_without_overwriting_the_newer_entry() {
        let fake = FakeBackend::new(Reply::Answer("a stale answer".to_string()));
        let cache = cache();
        let stale = blocked("%1", "Merge now?");
        let id = stale.pane.id.qualified();
        let stale_key = key_of(&stale);

        // While the (imagined) fill for `stale_key` was in flight, a newer
        // prompt arrived and its own miss already overwrote the entry.
        let newer = blocked("%1", "Ship it?");
        let newer_key = key_of(&newer);
        let newer_template = template(&newer);
        cache
            .lock()
            .unwrap()
            .insert(id.clone(), (newer_key.clone(), newer_template.clone()));

        fill(
            fake.clone(),
            "cleanup-model".to_string(),
            stale,
            id.clone(),
            stale_key,
            Arc::clone(&cache),
        )
        .await;

        assert_eq!(
            stored(&cache, &id),
            Some((newer_key, newer_template)),
            "a fill answering a superseded key must not clobber the newer entry"
        );
        assert_eq!(fake.calls(), 1, "the stale fill still asked the backend once");
    }

    #[tokio::test(start_paused = true)]
    async fn a_fill_that_hangs_leaves_the_template_and_is_never_retried() {
        let fake = FakeBackend::new(Reply::Hang);
        let cache = cache();
        let card = blocked("%1", "Merge now?");
        let id = card.pane.id.qualified();
        let key = key_of(&card);
        let expected = template(&card);
        cache
            .lock()
            .unwrap()
            .insert(id.clone(), (key.clone(), expected.clone()));

        let handle = tokio::spawn(fill(
            fake.clone(),
            "cleanup-model".to_string(),
            card.clone(),
            id.clone(),
            key,
            Arc::clone(&cache),
        ));
        // A mocked clock: no real ten-second wait sits in this suite.
        tokio::time::advance(SUMMARY_LIMIT + Duration::from_millis(1)).await;
        handle.await.expect("fill completes once the timeout fires");

        assert_eq!(
            stored(&cache, &id).map(|(_, sentence)| sentence),
            Some(expected.clone()),
            "a timed-out fill leaves the template in place"
        );
        assert_eq!(fake.calls(), 1);

        // The next sweep is still a cache hit: this key is never retried.
        let mut cards = vec![blocked("%1", "Merge now?")];
        summarize(&fake, Some("cleanup-model"), &mut cards, &cache).await;
        assert_eq!(cards[0].summary.as_deref(), Some(expected.as_str()));
        assert_eq!(fake.calls(), 1, "no retry for the same key");
    }

    #[tokio::test]
    async fn a_fill_error_leaves_the_template_in_place() {
        let fake = FakeBackend::new(Reply::Fail("the model said nothing usable".to_string()));
        let cache = cache();
        let card = blocked("%1", "Merge now?");
        let id = card.pane.id.qualified();
        let key = key_of(&card);
        let expected = template(&card);
        cache
            .lock()
            .unwrap()
            .insert(id.clone(), (key.clone(), expected.clone()));

        fill(
            fake.clone(),
            "cleanup-model".to_string(),
            card,
            id.clone(),
            key.clone(),
            Arc::clone(&cache),
        )
        .await;

        assert_eq!(stored(&cache, &id), Some((key, expected)));
    }

    // A candidate `settle` refuses to speak (a path, an option
    // list, ...) now goes through the same rejection inside `fill`, and lands
    // right back on the template it already replaced nothing about.
    #[tokio::test]
    async fn an_unhearable_fill_candidate_settles_on_the_template() {
        let fake = FakeBackend::new(Reply::Answer(
            "Wants you to review src/main.rs, pick 1. Restart or 2. Skip.".to_string(),
        ));
        let cache = cache();
        let card = blocked("%1", "Merge now?");
        let id = card.pane.id.qualified();
        let key = key_of(&card);
        let expected = template(&card);
        cache
            .lock()
            .unwrap()
            .insert(id.clone(), (key.clone(), expected.clone()));

        fill(
            fake.clone(),
            "cleanup-model".to_string(),
            card,
            id.clone(),
            key.clone(),
            Arc::clone(&cache),
        )
        .await;

        assert_eq!(stored(&cache, &id), Some((key, expected)));
    }

    #[tokio::test]
    async fn a_new_question_in_the_same_pane_is_a_miss_that_spawns_a_new_fill() {
        let fake = FakeBackend::new(Reply::Answer(
            "claude in cook:1 is asking about tabs versus spaces.".to_string(),
        ));
        let cache = cache();

        let mut first = vec![blocked("%1", "Tabs or spaces?")];
        summarize(&fake, Some("cleanup-model"), &mut first, &cache).await;
        tokio::task::yield_now().await;
        assert_eq!(fake.calls(), 1);

        fake.set_reply(Reply::Answer(
            "claude in cook:1 is asking about the merge strategy.".to_string(),
        ));
        let mut second = vec![blocked("%1", "Merge now?")];
        let expected_template = template(&second[0]);
        summarize(&fake, Some("cleanup-model"), &mut second, &cache).await;
        assert_eq!(
            second[0].summary.as_deref(),
            Some(expected_template.as_str()),
            "the new question's own miss serves its template first"
        );
        tokio::task::yield_now().await;
        assert_eq!(fake.calls(), 2, "a new question in the same pane is a miss");
    }

    #[tokio::test]
    async fn a_pane_leaving_and_returning_with_the_same_question_reruns_the_model() {
        let fake = FakeBackend::new(Reply::Answer(
            "claude in cook:1 is asking about the merge strategy.".to_string(),
        ));
        let cache = cache();

        let mut present = vec![blocked("%1", "Merge now?")];
        summarize(&fake, Some("cleanup-model"), &mut present, &cache).await;
        tokio::task::yield_now().await;
        assert_eq!(fake.calls(), 1);

        // The pane leaves the board entirely — its cache entry is pruned.
        let mut gone: Vec<Card> = vec![];
        summarize(&fake, Some("cleanup-model"), &mut gone, &cache).await;

        let mut back = vec![blocked("%1", "Merge now?")];
        summarize(&fake, Some("cleanup-model"), &mut back, &cache).await;
        tokio::task::yield_now().await;
        assert_eq!(
            fake.calls(),
            2,
            "the departed pane's cache entry must not survive its absence"
        );
    }

    #[tokio::test]
    async fn no_configured_model_settles_on_the_template_without_calling_the_backend() {
        let fake = FakeBackend::new(Reply::Answer("should never be seen".to_string()));
        let cache = cache();
        let card = blocked("%1", "Merge now?");
        let expected = template(&card);
        let mut cards = vec![card];
        summarize(&fake, None, &mut cards, &cache).await;
        assert_eq!(cards[0].summary.as_deref(), Some(expected.as_str()));
        tokio::task::yield_now().await;
        assert_eq!(fake.calls(), 0, "no model configured spawns no fill");
    }

    // Single-flight falls out of insert-before-spawn: two sweeps
    // racing the same new prompt spawn one fill between them, because the
    // second sweep finds the first sweep's template already cached.
    #[tokio::test]
    async fn two_sweeps_racing_the_same_new_prompt_spawn_one_fill() {
        let fake = FakeBackend::new(Reply::Answer(
            "claude in cook:1 is asking about the merge strategy.".to_string(),
        ));
        let cache = cache();

        let mut first = vec![blocked("%1", "Merge now?")];
        summarize(&fake, Some("cleanup-model"), &mut first, &cache).await;
        let mut second = vec![blocked("%1", "Merge now?")];
        summarize(&fake, Some("cleanup-model"), &mut second, &cache).await;

        let expected = template(&first[0]);
        assert_eq!(first[0].summary.as_deref(), Some(expected.as_str()));
        assert_eq!(
            second[0].summary, first[0].summary,
            "the racing sweep found the same template already cached"
        );

        tokio::task::yield_now().await;
        assert_eq!(
            fake.calls(),
            1,
            "the second sweep must not have spawned a fill of its own"
        );
    }
}
