//! FreeSWITCH media bug callback translating `ABC_READ`, `ABC_WRITE_REPLACE`, and `ABC_CLOSE`
//! into disjoint calls on [`BugData`].

use std::cell::UnsafeCell;
use std::ffi::c_void;

use audio_fork::fork::{CaptureSide, ForkCloser, ForkId, PlayoutSide};
use freeswitch::{ABC_CLOSE, ABC_READ, ABC_WRITE_REPLACE, FALSE, MediaBug, TRUE, sys};
use tracing::info;

/// User data owned by FreeSWITCH from `add_media_bug` until `ABC_CLOSE`.
///
/// `ABC_READ` and `ABC_WRITE_REPLACE` can execute concurrently on separate threads under
/// FreeSWITCH's shared `bug_rwlock`, so the callback borrows `&BugData` and isolates mutable
/// capture state inside [`UnsafeCell`], which only `ABC_READ` touches under `bp->read_mutex`.
#[derive(Debug)]
pub struct BugData {
    /// Capture state touched exclusively in `ABC_READ` while FreeSWITCH holds `bp->read_mutex`.
    pub capture: UnsafeCell<Option<CaptureSide>>,
    /// Thread-safe playout state touched via `&self` in `ABC_WRITE_REPLACE`; `None` without playout.
    pub playout: Option<PlayoutSide>,
    /// Lifecycle handle used on panic and reclaimed at `ABC_CLOSE`.
    pub closer: ForkCloser,
    pub id: ForkId,
    /// Distinguishes this fork's registry entry from a later fork reusing `id`.
    pub serial: u64,
}

/// Dispatches FreeSWITCH media bug callbacks behind a panic barrier that prunes only the panicking
/// fork.
pub unsafe extern "C" fn callback(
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
            // SAFETY: FreeSWITCH passed `bug` to this `ABC_READ` callback.
            unsafe { MediaBug::from_raw(bug).read_frames(|samples| capture.on_read(samples)) };
            TRUE
        }
        ABC_WRITE_REPLACE => {
            let data = unsafe { &*data };
            let playout = data
                .playout
                .as_ref()
                .expect("ABC_WRITE_REPLACE without playout");
            // SAFETY: FreeSWITCH passed `bug` to this `ABC_WRITE_REPLACE` callback.
            unsafe {
                MediaBug::from_raw(bug)
                    .replace_write_frame(|frame| playout.on_write_replace(frame));
            }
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
