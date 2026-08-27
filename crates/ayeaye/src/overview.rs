//! The overview endpoint's effectful half: the pane list, each pane's
//! transcript tail, and each pane's screen, gathered and handed to the core.
//!
//! What any of it *means* — which state wins, which pane sorts first, what
//! the body says — is `ayeaye_core::overview`'s. This module is the reading:
//! one `list-panes`, then per pane the session resolution, a bounded tail of
//! its transcript, and one `capture-pane` for the prompt. That is the
//! daemon's own cost per poll, and `Agents::behind` was put on the blocking
//! pool in advance of exactly this caller.

use std::future::Future;
use std::io::Read;
use std::pin::Pin;
use std::sync::Arc;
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
use crate::tmux::Trouble;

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
    let voice = settings.voice.probe().await.ok();
    match cards(settings).await {
        Ok(cards) => overview::merge(&overview::body(here, &cards, voice, None), &hub.hosts()),
        Err(trouble) => {
            eprintln!("ayeaye: {trouble}");
            overview::merge(
                &overview::body(here, &[], voice, Some(&trouble.to_string())),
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
