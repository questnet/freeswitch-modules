//! `uuid_audio_fork` FreeSWITCH API command handler: parses arguments and dispatches `start`,
//! `stop`, and `send_text` against the fork registry.

use std::ffi::{CStr, c_char};
use std::sync::Arc;

use audio_fork::api::{self, Action, ParseError, Start};
use audio_fork::fork::{Config, Fork, ForkId, Metadata, Resample, Resamplers, Timeouts};
use freeswitch::{STATUS_SUCCESS, Session, Status, Stream, sys};
use tracing::{error, info};

use crate::bug;
use crate::host::{ForkHost, FsResampler};
use crate::registry::{self, AttachOutcome};

pub const SYNTAX: &CStr = c"<uuid> [start | stop | send_text] [ws-url] [mono | mixed | stereo] [8k | 16k | <rate>] [bugname] [metadata] [true | playback] [true] [bidirectional sample rate]";
const OK: &str = "+OK Success\n";
const FAILED: &str = "-ERR Operation Failed\n";

/// Handles `uuid_audio_fork` invocations from FreeSWITCH behind a panic barrier so unwinding never
/// crosses C FFI.
pub unsafe extern "C" fn api(
    cmd: *const c_char,
    _session: *mut sys::switch_core_session_t,
    stream: *mut sys::switch_stream_handle_t,
) -> Status {
    // Keep both command handling and `stream.write` inside `guard` so no panic can cross `extern "C"`.
    freeswitch::guard("uuid_audio_fork", STATUS_SUCCESS, || {
        let mut stream = unsafe { Stream::from_raw(stream) };
        let cmd = (!cmd.is_null()).then(|| unsafe { CStr::from_ptr(cmd) });
        let reply = freeswitch::guard("uuid_audio_fork", FAILED.to_string(), || run_api(cmd));
        stream.write(&reply);
        STATUS_SUCCESS
    })
}

fn run_api(cmd: Option<&CStr>) -> String {
    let tokens = cmd
        .map(|c| freeswitch::separate_string(c, b' ', 10))
        .unwrap_or_default();
    #[cfg(feature = "test-hooks")]
    if let Some(reply) = test_hook(&tokens) {
        return reply;
    }
    let command = match api::parse(&tokens) {
        Ok(command) => command,
        Err(ParseError::Usage(reason)) => {
            error!("uuid_audio_fork: {reason}");
            return format!("-USAGE: {}\n", SYNTAX.to_string_lossy());
        }
        Err(e @ ParseError::Unsupported(_)) => {
            error!("uuid_audio_fork: {e}");
            return FAILED.to_string();
        }
    };
    let Some(session) = Session::locate(&command.session) else {
        error!("uuid_audio_fork: no session {}", command.session);
        return FAILED.to_string();
    };
    let result = match command.action {
        Action::Start(start) => start_fork(&session, &command.session, start),
        Action::Stop { bugname, text } => {
            stop_fork(&session, fork_id(&command.session, bugname), text)
        }
        Action::SendText { bugname, text } => send_text(fork_id(&command.session, bugname), text),
    };
    match result {
        Ok(()) => OK.to_string(),
        Err(reason) => {
            error!(session = %command.session, "uuid_audio_fork: {reason}");
            FAILED.to_string()
        }
    }
}

fn start_fork(session: &Session, uuid: &str, start: Start) -> Result<(), String> {
    let id = fork_id(uuid, start.bugname);
    let metadata = start
        .metadata
        .map(Metadata::try_from)
        .transpose()
        .map_err(|e| format!("{id}: metadata: {e}"))?;
    registry::check_can_start(&id)?;
    if !session.pre_answer() {
        return Err(format!("{id}: channel cannot be pre-answered"));
    }
    let codec_rate = session
        .read_rate()
        .ok_or_else(|| format!("{id}: channel has no read codec"))?;
    let resamplers = Resamplers {
        capture: match start.direction.capture() {
            Some(c) => make_resampler(codec_rate, c.rate.hz(), c.channels())?,
            None => None,
        },
        playout: match start.direction.playout() {
            Some(p) => make_resampler(p.rate, codec_rate, 1)?,
            None => None,
        },
    };
    let (serial, runtime, events) = registry::reserve(id.clone())?;
    let config = Config {
        id: id.clone(),
        url: start.url.clone(),
        direction: start.direction,
        codec_rate,
        timeouts: Timeouts::default(),
    };
    let (media, handle, pending) = Fork::prepare(
        config,
        metadata,
        Arc::new(ForkHost::new(serial)),
        &events,
        resamplers,
        &runtime,
    );
    let Some(bug) = bug::attach(session, id.clone(), serial, start.direction, media) else {
        registry::unregister(&id, serial);
        return Err(format!("{id}: adding the media bug failed"));
    };
    match registry::attach(&id, serial, handle, bug, pending) {
        AttachOutcome::Attached => {
            info!(session = %uuid, "{id}: {:?} at codec {codec_rate} Hz, {}", start.direction, start.url);
            Ok(())
        }
        AttachOutcome::RemoveNow(reason) => {
            // SAFETY: `bug` was just attached to `session` and is owned by its live pool.
            unsafe { session.remove_media_bug(bug) };
            Err(format!("{id}: {reason}"))
        }
    }
}

fn make_resampler(
    from: u32,
    to: u32,
    channels: usize,
) -> Result<Option<Box<dyn Resample>>, String> {
    if from == to {
        return Ok(None);
    }
    freeswitch::Resampler::new(from, to, channels)
        .map(|r| Some(Box::new(FsResampler(r)) as Box<dyn Resample>))
}

fn stop_fork(session: &Session, id: ForkId, text: Option<String>) -> Result<(), String> {
    let (handle, bug) = registry::lookup(&id)?;
    info!(session = %id.session, "{id}: stop");
    handle.stop(text);
    // CLOSE acquires the module lock, so no lock is held across `remove_media_bug`.
    // SAFETY: `bug` was attached to `id.session`, which matches `session`.
    unsafe { session.remove_media_bug(bug) };
    Ok(())
}

fn send_text(id: ForkId, text: Option<String>) -> Result<(), String> {
    let (handle, _) = registry::lookup(&id)?;
    match text {
        Some(text) => handle
            .send_text(text)
            .map_err(|e| format!("{id}: send_text: {e}")),
        // Without a text payload, `send_text` only checks that the fork exists.
        None => Ok(()),
    }
}

/// `<uuid> test_panic_media|test_panic_task <bugname>` for panic containment tests (`test-hooks`).
#[cfg(feature = "test-hooks")]
fn test_hook(tokens: &[String]) -> Option<String> {
    use audio_fork::fork::PanicIn;
    let [session, hook, bugname] = tokens else {
        return None;
    };
    let place = match hook.as_str() {
        "test_panic_media" => PanicIn::Media,
        "test_panic_task" => PanicIn::Task,
        _ => return None,
    };
    let id = fork_id(session, bugname.clone());
    Some(match registry::lookup(&id) {
        Ok((handle, _)) => {
            handle.inject_panic(place);
            OK.to_string()
        }
        Err(_) => FAILED.to_string(),
    })
}

fn fork_id(session: &str, bugname: String) -> ForkId {
    ForkId {
        session: session.to_string(),
        bugname,
    }
}
