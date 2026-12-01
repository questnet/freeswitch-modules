//! Media bug pointer and frame read / write-replace helpers invoked inside FreeSWITCH callbacks.

use std::ffi::c_void;

use crate::module::STATUS_SUCCESS;
use crate::sys;

pub use sys::switch_abc_type_t::{
    SWITCH_ABC_TYPE_CLOSE as ABC_CLOSE, SWITCH_ABC_TYPE_READ as ABC_READ,
    SWITCH_ABC_TYPE_WRITE_REPLACE as ABC_WRITE_REPLACE,
};
pub use sys::switch_bool_t::{SWITCH_FALSE as FALSE, SWITCH_TRUE as TRUE};
pub use sys::switch_media_bug_flag_enum_t::{
    SMBF_READ_STREAM, SMBF_STEREO, SMBF_WRITE_REPLACE, SMBF_WRITE_STREAM,
};

pub type BugCallback = unsafe extern "C" fn(
    bug: *mut sys::switch_media_bug_t,
    user_data: *mut c_void,
    abc: sys::switch_abc_type_t::Type,
) -> sys::switch_bool_t::Type;

/// Handle to a FreeSWITCH media bug allocated from its session pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaBug(*mut sys::switch_media_bug_t);

// SAFETY: FreeSWITCH only dereferences this pointer while the owning session is locked.
unsafe impl Send for MediaBug {}

impl MediaBug {
    /// Wraps a raw FreeSWITCH media bug pointer as an opaque handle without dereferencing it.
    ///
    /// Each method that reads or mutates the bug enforces its own `unsafe` preconditions.
    pub fn from_raw(raw: *mut sys::switch_media_bug_t) -> Self {
        MediaBug(raw)
    }

    pub fn as_ptr(&self) -> *mut sys::switch_media_bug_t {
        self.0
    }

    /// Reads all captured frames currently available at the codec rate (interleaved for stereo).
    ///
    /// # Safety
    /// Call only from this bug's `ABC_READ` callback, where FreeSWITCH holds the bug's read mutex.
    pub unsafe fn read_frames(&self, mut each: impl FnMut(&[i16])) {
        // Double the byte capacity of `SWITCH_RECOMMENDED_BUFFER_SIZE`: `switch_core_media_bug_read`
        // checks `buflen` against single-channel packet bytes and writes `bytes * 2` for stereo.
        let mut buf = [0i16; sys::SWITCH_RECOMMENDED_BUFFER_SIZE as usize];
        loop {
            let mut frame = sys::switch_frame_t {
                data: buf.as_mut_ptr() as *mut c_void,
                buflen: sys::SWITCH_RECOMMENDED_BUFFER_SIZE,
                ..Default::default()
            };
            if unsafe { sys::switch_core_media_bug_read(self.0, &mut frame, TRUE) }
                != STATUS_SUCCESS
            {
                break;
            }
            let samples = frame.datalen as usize / 2;
            assert!(
                samples <= buf.len(),
                "media bug returned {samples} samples exceeding buffer of {}",
                buf.len()
            );
            if samples > 0 {
                each(&buf[..samples]);
            }
        }
    }

    /// Passes the outgoing mono write frame to `mix` and writes it back only when `mix` reports it
    /// modified the frame.
    ///
    /// # Safety
    /// Call only from this bug's `ABC_WRITE_REPLACE` callback, the only time FreeSWITCH keeps its
    /// write-replace frame valid.
    pub unsafe fn replace_write_frame(&self, mix: impl FnOnce(&mut [i16]) -> bool) {
        unsafe {
            let frame = sys::switch_core_media_bug_get_write_replace_frame(self.0);
            if frame.is_null() || (*frame).data.is_null() || (*frame).samples == 0 {
                return;
            }
            // Playout is mono; leave multi-channel frames untouched rather than truncating them.
            if (*frame).channels > 1 {
                return;
            }
            let count = (*frame).samples as usize;
            assert!(
                count * 2 <= (*frame).buflen as usize,
                "write-replace frame samples ({count}) exceed buflen ({})",
                (*frame).buflen
            );
            let samples = std::slice::from_raw_parts_mut((*frame).data as *mut i16, count);
            if mix(samples) {
                (*frame).channels = 1;
                (*frame).datalen = (*frame).samples * 2;
                sys::switch_core_media_bug_set_write_replace_frame(self.0, frame);
            }
        }
    }
}
