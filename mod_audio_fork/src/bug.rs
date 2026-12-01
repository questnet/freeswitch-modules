//! FreeSWITCH media bug attachment and callback dispatch (`ABC_READ`, `ABC_WRITE_REPLACE`, and
//! `ABC_CLOSE`).

use std::cell::UnsafeCell;
use std::ffi::c_void;

use audio_fork::api::{Direction, Mix};
use audio_fork::fork::{CaptureSide, ForkCloser, ForkId, MediaSide, PlayoutSide};
use freeswitch::{
    ABC_CLOSE, ABC_READ, ABC_WRITE_REPLACE, FALSE, MediaBug, SMBF_READ_STREAM, SMBF_STEREO,
    SMBF_WRITE_REPLACE, SMBF_WRITE_STREAM, Session, TRUE, sys,
};
use tracing::info;

/// Attaches a FreeSWITCH media bug backed by `media` to `session`.
///
/// Returns `None` if FreeSWITCH rejects the bug, reclaiming the callback state and closing `media`
/// before returning so nothing leaks.
pub fn attach(
    session: &Session,
    id: &ForkId,
    serial: u64,
    direction: Direction,
    media: MediaSide,
) -> Option<MediaBug> {
    let mut flags = match direction.capture().map(|c| c.mix) {
        None => 0,
        Some(Mix::Mono) => SMBF_READ_STREAM,
        Some(Mix::Mixed) => SMBF_READ_STREAM | SMBF_WRITE_STREAM,
        Some(Mix::Stereo) => SMBF_READ_STREAM | SMBF_WRITE_STREAM | SMBF_STEREO,
    };
    if direction.playout().is_some() {
        flags |= SMBF_WRITE_REPLACE;
    }
    let MediaSide {
        capture,
        playout,
        closer,
    } = media;
    let data = Box::into_raw(Box::new(BugData {
        capture: UnsafeCell::new(capture),
        playout,
        closer,
        id: id.clone(),
        serial,
    }));
    // SAFETY: `callback` handles every ABC type on `BugData` behind a panic barrier and reclaims
    // `data` exactly once in `ABC_CLOSE`.
    let bug = unsafe { session.add_media_bug(&id.bugname, callback, data as *mut c_void, flags) };
    if bug.is_none() {
        // SAFETY: FreeSWITCH rejected the bug, so no callback will ever touch or free `data`.
        unsafe { Box::from_raw(data) }.closer.on_close();
    }
    bug
}

/// Dispatches FreeSWITCH media bug callbacks behind a panic barrier that prunes only the panicking
/// fork.
unsafe extern "C" fn callback(
    bug: *mut sys::switch_media_bug_t,
    user_data: *mut c_void,
    abc: sys::switch_abc_type_t::Type,
) -> sys::switch_bool_t::Type {
    let data = user_data as *mut BugData;
    freeswitch::guard_with(
        "media bug callback",
        |message| on_panic(data, abc, message),
        || unsafe { dispatch(bug, data, abc) },
    )
}

unsafe fn dispatch(
    bug: *mut sys::switch_media_bug_t,
    data: *mut BugData,
    abc: sys::switch_abc_type_t::Type,
) -> sys::switch_bool_t::Type {
    match abc {
        ABC_READ => {
            let data = unsafe { &*data };
            // SAFETY: FreeSWITCH acquires `bp->read_mutex` around `SWITCH_ABC_TYPE_READ`
            // (`switch_core_io.c:724-744`), and no other callback reads or writes `data.capture`.
            let capture = unsafe { &mut *data.capture.get() }
                .as_mut()
                .expect("ABC_READ without capture");
            let bug = MediaBug::from_raw(bug);
            // SAFETY: FreeSWITCH passed `bug` to this `ABC_READ` callback.
            unsafe { bug.read_frames(|samples| capture.on_read(samples)) };
            TRUE
        }
        ABC_WRITE_REPLACE => {
            let data = unsafe { &*data };
            let playout = data
                .playout
                .as_ref()
                .expect("ABC_WRITE_REPLACE without playout");
            let bug = MediaBug::from_raw(bug);
            // SAFETY: FreeSWITCH passed `bug` to this `ABC_WRITE_REPLACE` callback.
            unsafe { bug.replace_write_frame(|frame| playout.on_write_replace(frame)) };
            TRUE
        }
        ABC_CLOSE => {
            // SAFETY: FreeSWITCH unlinks the bug under `wrlock(session->bug_rwlock)` before
            // invoking `SWITCH_ABC_TYPE_CLOSE` exactly once, so `data` is exclusively owned here.
            let BugData {
                closer, id, serial, ..
            } = *unsafe { Box::from_raw(data) };
            // Cancel the fork before unregistering so a replacement fork cannot observe its events.
            closer.on_close();
            crate::registry::unregister(&id, serial);
            info!(session = %id.session, "{id}: bug closed");
            TRUE
        }
        _ => TRUE,
    }
}

fn on_panic(
    data: *mut BugData,
    abc: sys::switch_abc_type_t::Type,
    message: &str,
) -> sys::switch_bool_t::Type {
    // Returning FALSE makes FreeSWITCH prune the bug so CLOSE runs and tears down this fork only.
    if abc != ABC_CLOSE {
        // SAFETY: `closer` is disjoint from `capture` and remains valid until `ABC_CLOSE`.
        unsafe { &*data }.closer.panicked(message);
    }
    FALSE
}

/// User data owned by FreeSWITCH from `add_media_bug` until `ABC_CLOSE`.
///
/// `ABC_READ` and `ABC_WRITE_REPLACE` can execute concurrently on separate threads under
/// FreeSWITCH's shared `bug_rwlock`, so the callback borrows `&BugData` and isolates mutable
/// capture state inside [`UnsafeCell`], which only `ABC_READ` touches under `bp->read_mutex`.
#[derive(Debug)]
struct BugData {
    /// Capture state touched exclusively in `ABC_READ` while FreeSWITCH holds `bp->read_mutex`.
    /// It is `None` in playback-only mode.
    capture: UnsafeCell<Option<CaptureSide>>,
    /// Thread-safe playout state touched via `&self` in `ABC_WRITE_REPLACE`. It is `None` without
    /// playout.
    playout: Option<PlayoutSide>,
    /// Lifecycle handle used on panic and reclaimed at `ABC_CLOSE`.
    closer: ForkCloser,
    id: ForkId,
    /// Distinguishes this fork's registry entry from a later fork reusing `id`.
    serial: u64,
}
