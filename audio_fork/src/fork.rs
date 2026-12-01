//! Lifecycle, audio handles, and host ports for one audio fork.
//!
//! [`Fork::start`] spawns the socket task and returns a [`MediaSide`] split into disjoint capture,
//! playout, and lifecycle handles so the host can drive read and write-replace callbacks on
//! separate threads without contention or aliasing, plus a cloneable [`ForkHandle`] for API control.

use std::any::Any;
use std::collections::VecDeque;
use std::ffi::CStr;
use std::fmt;
use std::sync::Arc;
#[cfg(feature = "test-hooks")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use rtrb::{Consumer, Producer, RingBuffer};
use serde_json::json;
use tokio::runtime::Handle;
use tokio::select;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{error, warn};

use crate::api::{Direction, WsUrl};
use crate::events::EventQueue;
use crate::playout::{Playout, Prebuffer};
use crate::socket;

/// Custom FreeSWITCH event subclasses fired by a fork (all reserved on load and freed on unload).
pub const SUBCLASSES: [&CStr; 7] = [
    c"mod_audio_fork::connect",
    c"mod_audio_fork::connect_failed",
    c"mod_audio_fork::disconnect",
    c"mod_audio_fork::error",
    c"mod_audio_fork::json",
    c"mod_audio_fork::kill_audio",
    c"mod_audio_fork::buffer_overrun",
];

/// Maximum length in bytes for start metadata and each `send_text` frame; longer text is rejected.
pub const MAX_TEXT_LEN: usize = 1024 * 1024;
const MAX_QUEUED_TEXTS: usize = 1024;
const MAX_QUEUED_TEXT_BYTES: usize = 4 * 1024 * 1024;
/// Capture buffered while the server is slow, in seconds of audio at the target rate.
const CAPTURE_BUFFER_SECS: usize = 2;

/// Identifies one fork by its FreeSWITCH session UUID and media bug name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ForkId {
    pub session: String,
    pub bugname: String,
}

impl fmt::Display for ForkId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.session, self.bugname)
    }
}

/// Custom event emitted by a fork to its host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Connect,
    ConnectFailed {
        reason: String,
    },
    /// Server `disconnect` message payload (`data`), or `None` when the connection dropped.
    Disconnect(Option<String>),
    /// Server `error` message payload (`data`), a panic reason, or `None` when `data` was omitted.
    Error(Option<String>),
    /// Server `json` message serialized whole.
    Json(String),
    KillAudio,
    BufferOverrun,
}

impl Event {
    pub fn subclass(&self) -> &'static CStr {
        match self {
            Event::Connect => SUBCLASSES[0],
            Event::ConnectFailed { .. } => SUBCLASSES[1],
            Event::Disconnect(_) => SUBCLASSES[2],
            Event::Error(_) => SUBCLASSES[3],
            Event::Json(_) => SUBCLASSES[4],
            Event::KillAudio => SUBCLASSES[5],
            Event::BufferOverrun => SUBCLASSES[6],
        }
    }

    pub fn body(&self) -> Option<String> {
        match self {
            Event::ConnectFailed { reason } => Some(json!({ "reason": reason }).to_string()),
            Event::Disconnect(body) | Event::Error(body) => body.clone(),
            Event::Json(body) => Some(body.clone()),
            Event::Connect | Event::KillAudio | Event::BufferOverrun => None,
        }
    }
}

/// Per-fork host control callbacks, keyed by session UUID so a hung-up call is a no-op.
pub trait Host: Send + Sync + 'static {
    /// Interrupts active playback on the channel (`CF_BREAK`).
    fn break_playback(&self, session: &str);
    /// Removes the fork's media bug after its socket task panicked.
    fn end(&self, fork: &ForkId);
}

/// Converts interleaved L16 samples between two sample rates.
pub trait Resample: Send {
    fn process(&mut self, input: &[i16], output: &mut Vec<i16>);
}

/// Configuration for starting one audio fork.
#[derive(Debug, Clone)]
pub struct Config {
    pub id: ForkId,
    pub url: WsUrl,
    pub direction: Direction,
    /// Sample rate of frames delivered by the host media thread; must be non-zero.
    pub codec_rate: u32,
    pub timeouts: Timeouts,
}

/// Optional host resamplers; each is `None` when source and destination rates match or the
/// direction is inactive.
#[derive(Default)]
pub struct Resamplers {
    /// Resamples captured audio from the codec rate to the server rate (interleaved for stereo).
    pub capture: Option<Box<dyn Resample>>,
    /// Resamples playout audio from the server rate to the codec rate (mono).
    pub playout: Option<Box<dyn Resample>>,
}

impl fmt::Debug for Resamplers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Resamplers")
            .field("capture", &self.capture.is_some())
            .field("playout", &self.playout.is_some())
            .finish()
    }
}

/// Connect and close timeouts for a fork's WebSocket task.
#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    /// Budget for TCP connect, TLS, and the WebSocket handshake combined.
    pub connect: Duration,
    /// Budget for flushing queued texts and sending the WebSocket close frame after CLOSE.
    pub close: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Timeouts {
            connect: Duration::from_secs(10),
            close: Duration::from_secs(2),
        }
    }
}

/// Initial text frame validated against [`MAX_TEXT_LEN`] upfront so callers reject oversized
/// metadata before side effects and [`Fork::prepare`] stays infallible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Metadata(String);

impl TryFrom<String> for Metadata {
    type Error = MetadataTooLong;

    fn try_from(text: String) -> Result<Self, MetadataTooLong> {
        if text.len() > MAX_TEXT_LEN {
            return Err(MetadataTooLong);
        }
        Ok(Metadata(text))
    }
}

/// Error returned by [`Metadata::try_from`] when initial metadata exceeds [`MAX_TEXT_LEN`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetadataTooLong;

impl fmt::Display for MetadataTooLong {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("text exceeds 1 MB")
    }
}

/// Error returned by [`ForkHandle::send_text`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextError {
    TooLong,
    QueueFull,
    /// The connection failed, ended, or the fork is stopping.
    NotOpen,
}

impl fmt::Display for TextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TextError::TooLong => "text exceeds 1 MB",
            TextError::QueueFull => "too many texts waiting to be sent",
            TextError::NotOpen => "connection is not open",
        })
    }
}

/// Where to trigger an injected panic in containment tests (`test-hooks` feature).
#[cfg(feature = "test-hooks")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanicIn {
    /// On the next captured audio frame.
    Media,
    /// In the socket task when it next wakes.
    Task,
}

/// Entry point for spawning a fork's socket task and creating its media and control handles.
#[derive(Debug)]
pub struct Fork;

impl Fork {
    /// Convenience entry point for callers that do not need to attach a host bug before the socket
    /// task begins.
    pub fn start(
        config: Config,
        metadata: Option<Metadata>,
        host: Arc<dyn Host>,
        events: &EventQueue,
        resamplers: Resamplers,
        runtime: &Handle,
    ) -> (MediaSide, ForkHandle) {
        let (media, handle, pending) =
            Self::prepare(config, metadata, host, events, resamplers, runtime);
        pending.spawn();
        (media, handle)
    }

    /// Builds a fork's media and control handles without spawning its socket task yet so the host
    /// can attach its media bug before any task or panic supervisor runs.
    pub fn prepare(
        config: Config,
        metadata: Option<Metadata>,
        host: Arc<dyn Host>,
        events: &EventQueue,
        resamplers: Resamplers,
        runtime: &Handle,
    ) -> (MediaSide, ForkHandle, PendingFork) {
        assert!(config.codec_rate > 0, "codec rate must be positive");
        let mut state = State::default();
        if let Some(Metadata(metadata)) = metadata {
            state.bytes = metadata.len();
            state.texts.push_back(metadata);
        }
        let playout = config
            .direction
            .playout()
            .map(|_| Arc::new(Playout::default()));
        let shared = Arc::new(Shared {
            id: config.id.clone(),
            state: Mutex::new(state),
            wake: Notify::new(),
            bug_closed: CancellationToken::new(),
            events: events.clone(),
            playout: playout.clone(),
            #[cfg(feature = "test-hooks")]
            inject: Inject::default(),
        });
        let inbound = config.direction.playout().map(|p| socket::Inbound {
            prebuffer: Prebuffer::new(p.rate, config.codec_rate),
            resampler: resamplers.playout,
        });
        let (capture_side, consumer) = match config.direction.capture() {
            Some(c) => {
                let capacity = c.rate.hz() as usize * c.channels() * CAPTURE_BUFFER_SECS;
                let (producer, consumer) = RingBuffer::new(capacity);
                (
                    Some(CaptureSide {
                        shared: shared.clone(),
                        runtime: runtime.clone(),
                        capture: producer,
                        resampler: resamplers.capture,
                        resampled: Vec::new(),
                        overrun_notified: false,
                    }),
                    Some(consumer),
                )
            }
            None => (None, None),
        };
        let pending = PendingFork(Some(Prepared {
            config,
            shared: shared.clone(),
            host,
            capture: consumer,
            inbound,
            runtime: runtime.clone(),
        }));
        let media = MediaSide {
            capture: capture_side,
            playout: playout.map(|playout| PlayoutSide { playout }),
            closer: ForkCloser {
                shared: shared.clone(),
                runtime: runtime.clone(),
            },
        };
        (media, ForkHandle { shared }, pending)
    }
}

/// Prepared socket task and panic supervisor waiting to be spawned once the host attaches its bug.
///
/// Dropping it without calling [`PendingFork::spawn`] marks the fork ended so its [`ForkHandle`]
/// rejects further `send_text` calls.
pub struct PendingFork(Option<Prepared>);

struct Prepared {
    config: Config,
    shared: Arc<Shared>,
    host: Arc<dyn Host>,
    capture: Option<Consumer<i16>>,
    inbound: Option<socket::Inbound>,
    runtime: Handle,
}

impl fmt::Debug for PendingFork {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingFork")
            .field("id", &self.0.as_ref().map(|p| &p.shared.id))
            .finish_non_exhaustive()
    }
}

impl PendingFork {
    /// Spawns the socket task and its panic supervisor unless the bug was already closed.
    pub fn spawn(mut self) {
        let Some(prepared) = self.0.take() else {
            return;
        };
        if prepared.shared.bug_closed.is_cancelled() {
            prepared.shared.state.lock().phase = Phase::Ended;
            return;
        }
        let task = prepared.runtime.spawn(socket::run(
            prepared.config,
            prepared.shared.clone(),
            prepared.host.clone(),
            prepared.capture,
            prepared.inbound,
        ));
        prepared.runtime.spawn(supervise(
            task,
            prepared.shared,
            prepared.host,
            prepared.runtime.clone(),
        ));
    }
}

impl Drop for PendingFork {
    fn drop(&mut self) {
        if let Some(prepared) = self.0.take() {
            prepared.shared.state.lock().phase = Phase::Ended;
        }
    }
}

/// The media-thread handles returned by [`Fork::start`].
///
/// The fields are independent so the host can access `capture` on the read callback thread and
/// `playout` on the write-replace callback thread without sharing a mutable borrow.
#[derive(Debug)]
pub struct MediaSide {
    /// Capture path handle; `None` in `Playback` mode.
    pub capture: Option<CaptureSide>,
    /// Playout mixing handle; `None` in capture-only mode.
    pub playout: Option<PlayoutSide>,
    /// Lifecycle handle that ends the fork when dropped or closed.
    pub closer: ForkCloser,
}

impl MediaSide {
    /// Pushes a captured frame into the capture path (panics in `Playback` mode).
    pub fn on_read(&mut self, samples: &[i16]) {
        self.capture
            .as_mut()
            .expect("on_read without capture")
            .on_read(samples);
    }

    /// Mixes buffered playout audio into an outgoing frame (panics without playout).
    pub fn on_write_replace(&self, frame: &mut [i16]) -> bool {
        self.playout
            .as_ref()
            .expect("on_write_replace without playout")
            .on_write_replace(frame)
    }

    /// Ends the fork at the bug's CLOSE.
    pub fn on_close(self) {}
}

/// Single-threaded capture side owned exclusively by the host's read callback; never blocks.
pub struct CaptureSide {
    shared: Arc<Shared>,
    runtime: Handle,
    capture: Producer<i16>,
    resampler: Option<Box<dyn Resample>>,
    resampled: Vec<i16>,
    overrun_notified: bool,
}

impl fmt::Debug for CaptureSide {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CaptureSide")
            .field("id", &self.shared.id)
            .finish_non_exhaustive()
    }
}

impl CaptureSide {
    /// Pushes a captured frame at the codec rate, interleaved for stereo.
    pub fn on_read(&mut self, samples: &[i16]) {
        #[cfg(feature = "test-hooks")]
        if self.shared.inject.media.swap(false, Ordering::AcqRel) {
            panic!("injected in the media callback");
        }
        if self.shared.state.lock().phase != Phase::Open {
            return;
        }
        let samples = match &mut self.resampler {
            Some(resampler) => {
                self.resampled.clear();
                resampler.process(samples, &mut self.resampled);
                &self.resampled[..]
            }
            None => samples,
        };
        // Write whole frames only because a partial write would shift stereo channels.
        match self.capture.write_chunk_uninit(samples.len()) {
            Ok(chunk) => {
                chunk.fill_from_iter(samples.iter().copied());
                self.shared.wake.notify_one();
            }
            Err(_) => self.overrun(),
        }
    }

    fn overrun(&mut self) {
        if self.overrun_notified {
            return;
        }
        self.overrun_notified = true;
        error!(session = %self.shared.id.session, "{}: capture buffer full, dropping frames", self.shared.id);
        fire_soon(&self.shared, &self.runtime, Event::BufferOverrun);
    }
}

/// Thread-safe playout mixing handle for the host's write-replace callback; never blocks.
#[derive(Debug, Clone)]
pub struct PlayoutSide {
    playout: Arc<Playout>,
}

impl PlayoutSide {
    /// Mixes buffered server audio into `frame` and returns whether any samples were mixed.
    pub fn on_write_replace(&self, frame: &mut [i16]) -> bool {
        self.playout.mix_into(frame)
    }
}

/// Lifecycle owner for a fork's media bug; dropping it cancels the socket task.
#[derive(Debug)]
pub struct ForkCloser {
    shared: Arc<Shared>,
    runtime: Handle,
}

impl ForkCloser {
    /// Fires `error` after a contained panic in a media callback while FreeSWITCH prunes the bug.
    pub fn panicked(&self, message: &str) {
        fire_soon(&self.shared, &self.runtime, panic_event(message));
    }

    /// Signals the bug's CLOSE: the task flushes remaining texts, sends Close, and ends.
    pub fn on_close(self) {}
}

// Any drop path (a start that lost a race or a panic during CLOSE) must cancel the socket task.
impl Drop for ForkCloser {
    fn drop(&mut self) {
        self.shared.state.lock().begin_closing();
        self.shared.bug_closed.cancel();
    }
}

/// Control handle for API calls (`send_text`, `stop`); cloneable and usable from any thread.
#[derive(Debug, Clone)]
pub struct ForkHandle {
    shared: Arc<Shared>,
}

impl ForkHandle {
    #[cfg(feature = "test-hooks")]
    pub fn inject_panic(&self, place: PanicIn) {
        let flag = match place {
            PanicIn::Media => &self.shared.inject.media,
            PanicIn::Task => &self.shared.inject.task,
        };
        flag.store(true, Ordering::Release);
        self.shared.wake.notify_one();
    }

    /// Queues one text frame; texts sent before the connection opens go out right after metadata.
    pub fn send_text(&self, text: String) -> Result<(), TextError> {
        let mut state = self.shared.state.lock();
        if matches!(state.phase, Phase::Closing | Phase::Ended) {
            return Err(TextError::NotOpen);
        }
        state.push(text)?;
        drop(state);
        self.shared.wake.notify_one();
        Ok(())
    }

    /// Stops accepting new texts and schedules optional `text` as the final frame before Close if
    /// the connection is open. The fork finishes once the host runs CLOSE.
    pub fn stop(&self, text: Option<String>) {
        let mut state = self.shared.state.lock();
        if let Some(text) = text.filter(|_| state.phase == Phase::Open) {
            // The connection closes right after, so an over-limit final text is dropped with a warning.
            if let Err(e) = state.set_final_text(text) {
                warn!(session = %self.shared.id.session, "{}: final text not sent: {e}", self.shared.id);
            }
        }
        state.begin_closing();
        drop(state);
        self.shared.wake.notify_one();
    }
}

/// Extracts a string message from a caught panic payload, falling back to a fixed placeholder for
/// non-string payloads.
pub fn panic_message(payload: Box<dyn Any + Send>) -> String {
    match payload.downcast::<String>() {
        Ok(s) => *s,
        Err(payload) => payload
            .downcast_ref::<&str>()
            .map_or("(non-string panic payload)".to_string(), |s| s.to_string()),
    }
}

/// State shared by the media handles, the control handle, and the socket task.
#[derive(Debug)]
pub(crate) struct Shared {
    pub id: ForkId,
    pub state: Mutex<State>,
    /// Wakes the task when a capture frame, text, or stop arrives.
    pub wake: Notify,
    /// Cancelled at the bug's CLOSE so the task flushes texts, closes the WebSocket, and stops
    /// queueing events.
    pub bug_closed: CancellationToken,
    events: EventQueue,
    /// Present when server audio is played to the caller.
    pub playout: Option<Arc<Playout>>,
    #[cfg(feature = "test-hooks")]
    pub inject: Inject,
}

impl Shared {
    /// Queues `event` unless the bug's CLOSE has already run or arrives while waiting for room.
    ///
    /// Events queued before CLOSE still fire. A CLOSE between the cancellation check and the send
    /// lets this one event through, which is safe because a replacement fork with the same bugname
    /// fires nothing before its handshake.
    pub async fn fire(&self, event: Event) {
        if self.bug_closed.is_cancelled() {
            return;
        }
        select! {
            biased;
            _ = self.bug_closed.cancelled() => {}
            _ = self.events.fire(self.id.clone(), event) => {}
        }
    }
}

#[cfg(feature = "test-hooks")]
#[derive(Debug, Default)]
pub(crate) struct Inject {
    pub media: AtomicBool,
    pub task: AtomicBool,
}

/// Lifecycle phase and pending outbound texts guarded under one short lock.
#[derive(Debug, Default)]
pub(crate) struct State {
    pub phase: Phase,
    pub texts: VecDeque<String>,
    pub bytes: usize,
    /// Final frame submitted via `stop`, stored separately from `texts` so `drain_texts` cannot
    /// send it ahead of capture audio (pinned by `stop_sends_no_audio_after_the_final_text`).
    ///
    /// It is `None` until `stop` supplies a text while the connection is open.
    pub final_text: Option<String>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    #[default]
    Connecting,
    /// Captured audio is buffered only in this phase.
    Open,
    /// `stop` was called or CLOSE ran; no new texts are accepted and no more capture is drained.
    Closing,
    Ended,
}

impl State {
    /// Marks the handshake complete; returns `false` if `stop` arrived during the handshake.
    pub fn open(&mut self) -> bool {
        match self.phase {
            Phase::Connecting => {
                self.phase = Phase::Open;
                true
            }
            Phase::Closing => false,
            // Only the socket task opens or ends a fork, and it opens it once before ending it.
            Phase::Open | Phase::Ended => unreachable!("opening a fork that is {:?}", self.phase),
        }
    }

    fn begin_closing(&mut self) {
        if self.phase != Phase::Ended {
            self.phase = Phase::Closing;
        }
    }

    fn push(&mut self, text: String) -> Result<(), TextError> {
        self.check_limits(&text)?;
        self.bytes += text.len();
        self.texts.push_back(text);
        Ok(())
    }

    fn set_final_text(&mut self, text: String) -> Result<(), TextError> {
        self.check_limits(&text)?;
        self.final_text = Some(text);
        Ok(())
    }

    fn check_limits(&self, text: &str) -> Result<(), TextError> {
        if text.len() > MAX_TEXT_LEN {
            return Err(TextError::TooLong);
        }
        let queued = self.texts.len() + usize::from(self.final_text.is_some());
        let queued_bytes = self.bytes + self.final_text.as_ref().map_or(0, String::len);
        if queued >= MAX_QUEUED_TEXTS || queued_bytes + text.len() > MAX_QUEUED_TEXT_BYTES {
            return Err(TextError::QueueFull);
        }
        Ok(())
    }

    pub fn pop(&mut self) -> Option<String> {
        let text = self.texts.pop_front()?;
        self.bytes -= text.len();
        Some(text)
    }

    pub fn take_final_text(&mut self) -> Option<String> {
        self.final_text.take()
    }
}

/// Contains a socket task panic to this fork: marks it ended, logs at CRIT, fires `error`, and
/// asks the host to remove the bug on a blocking thread.
async fn supervise(
    task: JoinHandle<()>,
    shared: Arc<Shared>,
    host: Arc<dyn Host>,
    runtime: Handle,
) {
    // The other way a task ends with an Err is cancellation during runtime shutdown at unload.
    let Err(e) = task.await else { return };
    if !e.is_panic() {
        return;
    }
    shared.state.lock().phase = Phase::Ended;
    let message = panic_message(e.into_panic());
    let id = shared.id.clone();
    error!(target: "crit", session = %id.session, "{id}: socket task panicked: {message}");
    shared.fire(panic_event(&message)).await;
    if !shared.bug_closed.is_cancelled() {
        let end_id = id.clone();
        if let Err(err) = runtime.spawn_blocking(move || host.end(&end_id)).await
            && err.is_panic()
        {
            let message = panic_message(err.into_panic());
            error!(
                target: "crit",
                session = %id.session,
                "{id}: ending fork after panic panicked: {message}"
            );
        }
    }
}

/// Queues a media-thread event on a spawned task so the media thread never waits for queue room.
///
/// The task intentionally sends without re-checking `bug_closed` because the event occurred before
/// CLOSE and a media-callback panic triggers CLOSE immediately, before the task can run.
fn fire_soon(shared: &Arc<Shared>, runtime: &Handle, event: Event) {
    if shared.bug_closed.is_cancelled() {
        return;
    }
    let shared = shared.clone();
    runtime.spawn(async move { shared.events.fire(shared.id.clone(), event).await });
}

fn panic_event(message: &str) -> Event {
    Event::Error(Some(
        json!({ "reason": format!("panic: {message}") }).to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_failed_body_is_escaped_json() {
        let reason = "HTTP error: 400 \"Bad\"\nRequest\\".to_string();
        let body = Event::ConnectFailed {
            reason: reason.clone(),
        }
        .body()
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["reason"], reason);
    }
}
