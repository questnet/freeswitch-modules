//! Simulation tier (`docs/testing-plan.md#simulation-tier`): the core against a scripted server,
//! without FreeSWITCH. Frames are pushed by count; races are made deterministic by holding the
//! server's handshake until the test releases it.

mod common;

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use audio_fork::api::{Capture, CaptureRate, Direction, Mix, Playout};
use audio_fork::events::{EventQueue, EventSink};
use audio_fork::fork::{
    Config, Event, Fork, ForkId, Host, MAX_TEXT_LEN, MediaSide, Resamplers, TextError, Timeouts,
};
use common::{FRAME, start, start_direction, start_with};
use test_server::{Frame, Server};
use tokio::runtime::Handle;
use tokio::sync::Notify;
use tokio::time;

#[tokio::test(flavor = "multi_thread")]
async fn metadata_then_queued_texts_then_audio() {
    let mut server = Server::start().await;
    let (mut media, handle, host) =
        start(&server.url("/fork"), Some("{\"m\":1}"), Timeouts::default());
    handle.send_text("t1".to_string()).unwrap();
    handle.send_text("t2".to_string()).unwrap();
    // Nobody to send to yet: dropped, not buffered.
    media.on_read(&[1; 160]);
    let mut conn = server.accept().await;
    assert_eq!(conn.protocol.as_deref(), Some("audio.drachtio.org"));
    assert_eq!(conn.path, "/fork");
    host.wait_for(|e| *e == Event::Connect).await;
    media.on_read(&FRAME);
    assert_eq!(
        conn.next().await,
        Some(Frame::Text("{\"m\":1}".to_string()))
    );
    assert_eq!(conn.next().await, Some(Frame::Text("t1".to_string())));
    assert_eq!(conn.next().await, Some(Frame::Text("t2".to_string())));
    let audio = conn.audio(320).await;
    assert_eq!(audio.len(), 320);
    assert!(
        audio
            .chunks(2)
            .all(|s| i16::from_le_bytes([s[0], s[1]]) == 7)
    );
    media.on_close();
}

#[tokio::test(flavor = "multi_thread")]
async fn text_limits() {
    let mut server = Server::start().await;
    let (media, handle, _) = start(&server.url("/"), None, Timeouts::default());
    let mb = "x".repeat(MAX_TEXT_LEN);
    assert_eq!(handle.send_text(format!("{mb}x")), Err(TextError::TooLong));
    for _ in 0..4 {
        handle.send_text(mb.clone()).unwrap();
    }
    assert_eq!(handle.send_text("x".to_string()), Err(TextError::QueueFull));
    let _held = server.pending().await;
    media.on_close();

    let (media, handle, _) = start(&server.url("/"), None, Timeouts::default());
    for _ in 0..1024 {
        handle.send_text("x".to_string()).unwrap();
    }
    assert_eq!(handle.send_text("x".to_string()), Err(TextError::QueueFull));
    media.on_close();
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_connect_fires_connect_failed_once() {
    // Ephemeral port that nobody is listening on.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let (mut media, handle, host) = start(
        &format!("ws://127.0.0.1:{port}/"),
        None,
        Timeouts::default(),
    );
    let Event::ConnectFailed { reason } = host
        .wait_for(|e| matches!(e, Event::ConnectFailed { .. }))
        .await
    else {
        unreachable!()
    };
    assert!(!reason.is_empty());
    for _ in 0..1000 {
        media.on_read(&FRAME);
    }
    assert_eq!(handle.send_text("x".to_string()), Err(TextError::NotOpen));
    // Wait so any wrongly queued second event would reach the host.
    time::sleep(Duration::from_millis(100)).await;
    assert_eq!(host.events().len(), 1);
    media.on_close();
}

#[tokio::test(flavor = "multi_thread")]
async fn handshake_timeout_fires_connect_failed() {
    let mut server = Server::start().await;
    let timeouts = Timeouts {
        connect: Duration::from_millis(200),
        ..Timeouts::default()
    };
    let (media, _handle, host) = start(&server.url("/"), None, timeouts);
    let _held = server.pending().await;
    let failed = host
        .wait_for(|e| matches!(e, Event::ConnectFailed { .. }))
        .await;
    assert_eq!(
        failed,
        Event::ConnectFailed {
            reason: "connect timed out".to_string()
        }
    );
    media.on_close();
}

#[tokio::test(flavor = "multi_thread")]
async fn stalled_server_overruns_once() {
    let mut server = Server::start().await;
    let (mut media, _handle, host) = start(&server.url("/"), None, Timeouts::default());
    let conn = server.accept().await;
    host.wait_for(|e| *e == Event::Connect).await;
    conn.stall();
    // Push frames until the kernel buffers and the 2 s ring fill; 180k frames is 1 hour of audio.
    for i in 0..180_000 {
        media.on_read(&FRAME);
        if host.events().contains(&Event::BufferOverrun) {
            break;
        }
        if i % 50 == 0 {
            time::sleep(Duration::from_millis(1)).await;
        }
    }
    host.wait_for(|e| *e == Event::BufferOverrun).await;
    for _ in 0..1000 {
        media.on_read(&FRAME);
    }
    time::sleep(Duration::from_millis(100)).await;
    let overruns = host
        .events()
        .iter()
        .filter(|e| **e == Event::BufferOverrun)
        .count();
    assert_eq!(overruns, 1);
    media.on_close();
}

#[tokio::test(flavor = "multi_thread")]
async fn dropped_connection_fires_disconnect() {
    let mut server = Server::start().await;
    let (mut media, handle, host) = start(&server.url("/"), None, Timeouts::default());
    let conn = server.accept().await;
    host.wait_for(|e| *e == Event::Connect).await;
    conn.drop_tcp();
    host.wait_for(|e| *e == Event::Disconnect(None)).await;
    media.on_read(&FRAME);
    assert_eq!(handle.send_text("x".to_string()), Err(TextError::NotOpen));
    time::sleep(Duration::from_millis(100)).await;
    assert_eq!(host.events(), vec![Event::Connect, Event::Disconnect(None)]);
    media.on_close();
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_sends_the_final_text_before_closing() {
    let mut server = Server::start().await;
    let (mut media, handle, host) = start(&server.url("/"), None, Timeouts::default());
    let mut conn = server.accept().await;
    host.wait_for(|e| *e == Event::Connect).await;
    media.on_read(&FRAME);
    conn.audio(320).await;
    handle.stop(Some("{\"final\":true}".to_string()));
    assert_eq!(
        handle.send_text("late".to_string()),
        Err(TextError::NotOpen)
    );
    media.on_close();
    assert_eq!(conn.next_text().await, Some("{\"final\":true}".to_string()));
    assert_eq!(conn.next().await, Some(Frame::Close));
    assert_eq!(conn.next().await, None);
    time::sleep(Duration::from_millis(100)).await;
    assert_eq!(host.events(), vec![Event::Connect]);
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_sends_no_audio_after_the_final_text() {
    let mut server = Server::start().await;
    let (mut media, handle, host) = start(&server.url("/"), None, Timeouts::default());
    let mut conn = server.accept().await;
    host.wait_for(|e| *e == Event::Connect).await;
    // A full-size text keeps the task busy while a capture frame and the final text are queued.
    let big = "x".repeat(MAX_TEXT_LEN);
    handle.send_text(big.clone()).unwrap();
    media.on_read(&FRAME);
    handle.stop(Some("{\"final\":true}".to_string()));
    time::sleep(Duration::from_millis(50)).await;
    media.on_close();
    assert_eq!(conn.next_text().await, Some(big));
    assert_eq!(conn.next_text().await, Some("{\"final\":true}".to_string()));
    assert_eq!(conn.next().await, Some(Frame::Close));
}

#[tokio::test(flavor = "multi_thread")]
async fn queued_texts_survive_close_while_stalled() {
    let mut server = Server::start().await;
    let timeouts = Timeouts {
        close: Duration::from_secs(5),
        ..Timeouts::default()
    };
    let (media, handle, host) = start(&server.url("/"), None, timeouts);
    let mut conn = server.accept().await;
    host.wait_for(|e| *e == Event::Connect).await;
    conn.stall();
    // Fill TCP backpressure with 1 MB texts until the outbound text queue fills behind a stalled
    // send, so CLOSE arrives while texts are still queued.
    let mut accepted = 0usize;
    let mut queue_full = false;
    let filler = "x".repeat(MAX_TEXT_LEN - 5);
    for i in 0..64 {
        let payload = format!("{i:04}:{filler}");
        match handle.send_text(payload) {
            Ok(()) => {
                accepted += 1;
                time::sleep(Duration::from_millis(5)).await;
            }
            Err(TextError::QueueFull) => {
                queue_full = true;
                break;
            }
            Err(other) => panic!("unexpected send_text error: {other}"),
        }
    }
    assert!(queue_full, "no backpressure after {accepted} MB");
    media.on_close();
    conn.unstall();
    let mut received = 0usize;
    while let Some(frame) = conn.next().await {
        match frame {
            Frame::Text(t) => {
                let expected = format!("{received:04}:");
                assert!(t.starts_with(&expected), "missing text {expected}");
                received += 1;
            }
            Frame::Close => break,
            Frame::Binary(_) => {}
        }
    }
    assert_eq!(received, accepted);
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_while_connecting_sends_nothing() {
    let mut server = Server::start().await;
    let (mut media, handle, host) = start(&server.url("/"), Some("{}"), Timeouts::default());
    let pending = server.pending().await;
    handle.send_text("queued".to_string()).unwrap();
    media.on_read(&FRAME);
    handle.stop(Some("final".to_string()));
    media.on_close();
    // The connection attempt is dropped, so the handshake fails or ends immediately.
    if let Some(mut conn) = pending.try_accept().await {
        assert_eq!(conn.next().await, None);
    }
    time::sleep(Duration::from_millis(100)).await;
    assert_eq!(host.events(), vec![]);
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_while_connecting_fires_no_event_when_connect_fails() {
    let mut server = Server::start().await;
    let (media, handle, host) = start(&server.url("/"), Some("{}"), Timeouts::default());
    let pending = server.pending().await;
    handle.stop(None);
    // Server refuses the handshake before CLOSE arrives.
    pending.refuse();
    time::sleep(Duration::from_millis(100)).await;
    media.on_close();
    assert_eq!(host.events(), vec![]);
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_during_the_handshake_sends_nothing_before_close() {
    let mut server = Server::start().await;
    let (media, handle, host) = start(&server.url("/"), Some("{}"), Timeouts::default());
    let pending = server.pending().await;
    handle.stop(None);
    // CLOSE arrives only after the handshake finishes.
    let mut conn = pending.accept().await;
    assert_eq!(conn.next().await, Some(Frame::Close));
    media.on_close();
    time::sleep(Duration::from_millis(100)).await;
    assert_eq!(host.events(), vec![]);
}

#[tokio::test(flavor = "multi_thread")]
async fn hangup_during_connect_cancels_without_events() {
    let mut server = Server::start().await;
    // Short timeout so a task that failed to cancel would fire connect_failed before the check.
    let timeouts = Timeouts {
        connect: Duration::from_millis(100),
        ..Timeouts::default()
    };
    let (media, _handle, host) = start(&server.url("/"), None, timeouts);
    let _held = server.pending().await;
    media.on_close();
    time::sleep(Duration::from_millis(300)).await;
    assert_eq!(host.events(), vec![]);
}

#[tokio::test(flavor = "multi_thread")]
async fn inbound_messages_fire_their_events() {
    let mut server = Server::start().await;
    let (media, _handle, host) = start(&server.url("/"), None, Timeouts::default());
    let conn = server.accept().await;
    host.wait_for(|e| *e == Event::Connect).await;
    for ignored in [
        "not json",
        r#"{"type":"transfer","data":{"to":"x"}}"#,
        r#"{"type":"playAudio","data":{}}"#,
    ] {
        conn.send_text(ignored);
    }
    conn.send_text(r#"{"type":"json","z":1,"a":{"b":[1,2]}}"#);
    conn.send_text(r#"{"no_type": true}"#);
    conn.send_text(r#"{"type":"error","data":{"code":"x"}}"#);
    conn.send_text(r#"{"type":"disconnect"}"#);
    conn.send_text(r#"{"type":"killAudio"}"#);
    host.wait_for(|e| *e == Event::KillAudio).await;
    assert_eq!(
        host.events(),
        vec![
            Event::Connect,
            Event::Json(r#"{"type":"json","z":1,"a":{"b":[1,2]}}"#.to_string()),
            Event::Json(r#"{"no_type":true}"#.to_string()),
            Event::Error(Some(r#"{"code":"x"}"#.to_string())),
            Event::Disconnect(None),
            Event::KillAudio,
        ]
    );
    assert_eq!(*host.breaks.lock().unwrap(), vec!["session".to_string()]);
    media.on_close();
}

#[tokio::test(flavor = "multi_thread")]
async fn message_over_the_receive_limit_disconnects() {
    let mut server = Server::start().await;
    let (media, _handle, host) = start(&server.url("/"), None, Timeouts::default());
    let conn = server.accept().await;
    host.wait_for(|e| *e == Event::Connect).await;
    conn.send_text(format!(
        r#"{{"type":"json","x":"{}"}}"#,
        "x".repeat(MAX_TEXT_LEN)
    ));
    host.wait_for(|e| *e == Event::Disconnect(None)).await;
    assert_eq!(host.events(), vec![Event::Connect, Event::Disconnect(None)]);
    media.on_close();
}

#[tokio::test(flavor = "multi_thread")]
async fn binary_without_playout_is_ignored() {
    let mut server = Server::start().await;
    let (media, _handle, host) = start(&server.url("/"), None, Timeouts::default());
    let conn = server.accept().await;
    host.wait_for(|e| *e == Event::Connect).await;
    conn.send_binary(le_bytes([1; 4000]));
    conn.send_text(r#"{"type":"json"}"#);
    host.wait_for(|e| matches!(e, Event::Json(_))).await;
    assert_eq!(
        host.events(),
        vec![
            Event::Connect,
            Event::Json(r#"{"type":"json"}"#.to_string())
        ]
    );
    media.on_close();
}

#[tokio::test(flavor = "multi_thread")]
async fn playout_starts_after_the_prebuffer_and_kill_audio_discards_it() {
    let mut server = Server::start().await;
    let (media, _handle, host) =
        start_with(&server.url("/"), None, Some(8000), Timeouts::default());
    let conn = server.accept().await;
    host.wait_for(|e| *e == Event::Connect).await;
    // One sample short of the first threshold (320 * 4), split mid-sample.
    let first = le_bytes(1..=1279);
    conn.send_binary(first[..1001].to_vec());
    conn.send_binary(first[1001..].to_vec());
    conn.send_text(r#"{"type":"json"}"#);
    host.wait_for(|e| matches!(e, Event::Json(_))).await;
    let mut frame = [0; 160];
    assert!(!media.on_write_replace(&mut frame));
    assert_eq!(frame, [0; 160], "played before the prebuffer was full");

    conn.send_binary(le_bytes(1280..=4000));
    let played = next_played(&media).await;
    assert_eq!(played.to_vec(), (1..=160).collect::<Vec<i16>>());

    conn.send_text(r#"{"type":"killAudio"}"#);
    host.wait_for(|e| *e == Event::KillAudio).await;
    let mut frame = [0; 160];
    assert!(!media.on_write_replace(&mut frame));
    assert_eq!(frame, [0; 160], "buffered audio played after killAudio");
    media.on_close();
}

#[tokio::test(flavor = "multi_thread")]
async fn audio_sent_right_after_kill_audio_is_played() {
    let mut server = Server::start().await;
    let (media, _handle, host) =
        start_with(&server.url("/"), None, Some(8000), Timeouts::default());
    let conn = server.accept().await;
    host.wait_for(|e| *e == Event::Connect).await;
    // Exactly the first threshold: released whole, nothing left in the prebuffer.
    conn.send_binary(le_bytes(1..=1280));
    assert_eq!(first_played(&media).await, 1);
    // Barge-in: the next utterance follows the kill before the media thread's next frame.
    conn.send_text(r#"{"type":"killAudio"}"#);
    conn.send_binary(le_bytes(20001..=22000));
    conn.send_text(r#"{"type":"json"}"#);
    host.wait_for(|e| matches!(e, Event::Json(_))).await;
    assert_eq!(first_played(&media).await, 20001);
    media.on_close();
}

#[tokio::test(flavor = "multi_thread")]
async fn kill_audio_drops_what_the_prebuffer_still_holds() {
    let mut server = Server::start().await;
    let (media, _handle, host) =
        start_with(&server.url("/"), None, Some(8000), Timeouts::default());
    let conn = server.accept().await;
    host.wait_for(|e| *e == Event::Connect).await;
    conn.send_binary(le_bytes(1..=1280));
    // Under the next threshold (640): held back.
    conn.send_binary(le_bytes(1281..=1380));
    assert_eq!(first_played(&media).await, 1);
    conn.send_text(r#"{"type":"killAudio"}"#);
    host.wait_for(|e| *e == Event::KillAudio).await;
    let mut frame = [0; 160];
    media.on_write_replace(&mut frame);
    conn.send_binary(le_bytes(20001..=21000));
    assert_eq!(
        first_played(&media).await,
        20001,
        "the killed stream's tail was played"
    );
    media.on_close();
}

#[tokio::test(flavor = "multi_thread")]
async fn kill_audio_breaks_playback_and_clears_playout_before_firing_event() {
    let mut server = Server::start().await;
    let host = Arc::new(OrderedKillHost::default());
    let config = Config {
        id: ForkId {
            session: "session".to_string(),
            bugname: "bug".to_string(),
        },
        url: server.url("/").parse().unwrap(),
        direction: Direction::Bidi(
            Capture {
                mix: Mix::Mono,
                rate: CaptureRate::try_from(8000).unwrap(),
            },
            Playout { rate: 8000 },
        ),
        codec_rate: 8000,
        timeouts: Timeouts::default(),
    };
    let events = EventQueue::start(host.clone(), &Handle::current());
    let (media, _handle) = Fork::start(
        config,
        None,
        host.clone(),
        &events,
        Resamplers::default(),
        &Handle::current(),
    )
    .unwrap();
    let conn = server.accept().await;
    host.wait_for("connect").await;
    conn.send_binary(le_bytes(1..=1280));
    assert_eq!(first_played(&media).await, 1);

    // Wait until the event queue consumer is busy on another thread before sending killAudio.
    conn.send_text(r#"{"type":"json"}"#);
    host.wait_for("json_started").await;
    conn.send_text(r#"{"type":"killAudio"}"#);
    host.wait_for("kill_audio").await;
    let mut frame = [0; 160];
    assert!(!media.on_write_replace(&mut frame));
    let steps = host.steps.lock().unwrap().clone();
    let break_at = steps.iter().position(|&s| s == "break_playback");
    let kill_at = steps.iter().position(|&s| s == "kill_audio");
    assert!(
        break_at.is_some_and(|b| kill_at.is_some_and(|k| b < k)),
        "kill_audio fired before break_playback finished: {steps:?}"
    );
    assert_eq!(frame, [0; 160], "playout was not cleared before kill_audio");
    media.on_close();
}

#[tokio::test(flavor = "multi_thread")]
async fn playback_mode_plays_audio_and_has_no_capture() {
    let mut server = Server::start().await;
    let (media, _handle, host) = start_direction(
        &server.url("/"),
        Some("{}"),
        Direction::Playback(Playout { rate: 8000 }),
        Timeouts::default(),
    );
    assert!(media.capture.is_none());
    let mut conn = server.accept().await;
    host.wait_for(|e| *e == Event::Connect).await;
    conn.send_binary(le_bytes(1..=1280));
    assert_eq!(first_played(&media).await, 1);
    assert_eq!(conn.next().await, Some(Frame::Text("{}".to_string())));
    media.on_close();
    assert_eq!(conn.next().await, Some(Frame::Close));
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_capture_and_playout_run_on_separate_threads() {
    let mut server = Server::start().await;
    let (media, _handle, host) =
        start_with(&server.url("/"), None, Some(8000), Timeouts::default());
    let MediaSide {
        capture,
        playout,
        closer,
    } = media;
    let mut capture = capture.expect("bidi fork has capture");
    let playout = playout.expect("bidi fork has playout");
    let mut conn = server.accept().await;
    host.wait_for(|e| *e == Event::Connect).await;
    conn.send_binary(le_bytes(1..=4000));

    let reader = thread::spawn(move || {
        for _ in 0..20 {
            capture.on_read(&FRAME);
            thread::sleep(Duration::from_millis(1));
        }
    });
    let writer = thread::spawn(move || {
        // Poll for up to 5 s, matching `next_played`, so a loaded machine cannot starve the check.
        for _ in 0..5000 {
            let mut frame = [0i16; 160];
            if playout.on_write_replace(&mut frame) {
                return true;
            }
            thread::sleep(Duration::from_millis(1));
        }
        false
    });
    assert_eq!(conn.audio(320 * 20).await.len(), 320 * 20);
    reader.join().unwrap();
    assert!(writer.join().unwrap(), "playout never mixed a frame");
    closer.on_close();
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_the_media_side_ends_the_fork() {
    let mut server = Server::start().await;
    let (media, _handle, host) = start(&server.url("/"), None, Timeouts::default());
    let mut conn = server.accept().await;
    host.wait_for(|e| *e == Event::Connect).await;
    // A start that loses a race, or a panic in CLOSE, drops it without on_close().
    drop(media);
    assert_eq!(conn.next().await, Some(Frame::Close));
    assert_eq!(conn.next().await, None);
}

fn le_bytes(samples: impl IntoIterator<Item = i16>) -> Vec<u8> {
    samples.into_iter().flat_map(|s| s.to_le_bytes()).collect()
}

/// Polls the write-replace side until a frame carries non-zero playout samples.
async fn next_played(media: &MediaSide) -> [i16; 160] {
    for _ in 0..1000 {
        let mut frame = [0; 160];
        media.on_write_replace(&mut frame);
        if frame.iter().any(|&s| s != 0) {
            return frame;
        }
        time::sleep(Duration::from_millis(5)).await;
    }
    panic!("nothing played");
}

/// Returns the first non-zero sample from the first played frame.
async fn first_played(media: &MediaSide) -> i16 {
    next_played(media)
        .await
        .into_iter()
        .find(|&s| s != 0)
        .unwrap()
}

/// Records the order of `break_playback` and fired events, pausing in `json` (so the queue
/// consumer is busy on its own thread) and in `break_playback` (so an event queued ahead of it
/// overtakes it).
#[derive(Debug, Default)]
struct OrderedKillHost {
    steps: Mutex<Vec<&'static str>>,
    changed: Notify,
}

impl OrderedKillHost {
    fn record(&self, step: &'static str) {
        self.steps.lock().unwrap().push(step);
        self.changed.notify_waiters();
    }

    async fn wait_for(&self, step: &'static str) {
        let wait = async {
            loop {
                let notified = self.changed.notified();
                if self.steps.lock().unwrap().contains(&step) {
                    return;
                }
                notified.await;
            }
        };
        time::timeout(Duration::from_secs(10), wait)
            .await
            .unwrap_or_else(|_| {
                panic!("{step} did not occur; got {:?}", self.steps.lock().unwrap())
            });
    }
}

impl EventSink for OrderedKillHost {
    fn fire(&self, _fork: &ForkId, event: Event) {
        match event {
            Event::Connect => self.record("connect"),
            Event::Json(_) => {
                self.record("json_started");
                thread::sleep(Duration::from_millis(20));
            }
            Event::KillAudio => self.record("kill_audio"),
            _ => {}
        }
    }
}

impl Host for OrderedKillHost {
    fn break_playback(&self, _session: &str) {
        thread::sleep(Duration::from_millis(80));
        self.record("break_playback");
    }

    fn end(&self, _fork: &ForkId) {}
}
