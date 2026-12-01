//! RAII read-locked FreeSWITCH session handle for media bug control, channel flags, and events.

use std::ffi::{CStr, c_void};
use std::ptr;

use crate::bug::{BugCallback, MediaBug};
use crate::log::c_string;
use crate::module::STATUS_SUCCESS;
use crate::sys;

/// Session located by UUID and held under FreeSWITCH's session read lock until dropped.
#[derive(Debug)]
pub struct Session(*mut sys::switch_core_session_t);

impl Drop for Session {
    fn drop(&mut self) {
        unsafe { sys::switch_core_session_rwunlock(self.0) };
    }
}

impl Session {
    /// Looks up a live session by UUID and read-locks it; returns `None` if gone or hanging up.
    pub fn locate(uuid: &str) -> Option<Session> {
        let uuid = c_string(uuid);
        let raw = unsafe {
            sys::switch_core_session_perform_locate(
                uuid.as_ptr(),
                c"mod_audio_fork".as_ptr(),
                c"locate".as_ptr(),
                0,
            )
        };
        (!raw.is_null()).then(|| Session(raw))
    }

    pub fn as_ptr(&self) -> *mut sys::switch_core_session_t {
        self.0
    }

    /// Pre-answers the session's channel so media codecs are available before attaching a bug.
    pub fn pre_answer(&self) -> bool {
        unsafe {
            sys::switch_channel_perform_pre_answer(
                self.channel(),
                c"mod_audio_fork".as_ptr(),
                c"pre_answer".as_ptr(),
                0,
            ) == STATUS_SUCCESS
        }
    }

    /// Sample rate of the active read codec; `None` while the channel has no positive-rate codec.
    pub fn read_rate(&self) -> Option<u32> {
        unsafe {
            let codec = sys::switch_core_session_get_read_codec(self.0);
            if codec.is_null() || (*codec).implementation.is_null() {
                return None;
            }
            let mut implementation = sys::switch_codec_implementation_t::default();
            (sys::switch_core_session_get_read_impl(self.0, &mut implementation) == STATUS_SUCCESS)
                .then_some(implementation.actual_samples_per_second)
                .filter(|&rate| rate > 0)
        }
    }

    /// Interrupts active playback on the channel, matching `uuid_break`.
    pub fn set_break(&self) {
        unsafe {
            sys::switch_channel_set_flag_value(
                self.channel(),
                sys::switch_channel_flag_t::CF_BREAK,
                2,
            )
        };
    }

    /// Attaches a media bug. FreeSWITCH owns `user_data` until it invokes CLOSE exactly once; on
    /// `None`, ownership was not transferred.
    ///
    /// # Safety
    /// `callback` must safely handle `user_data` for every callback type until CLOSE.
    pub unsafe fn add_media_bug(
        &self,
        name: &str,
        callback: BugCallback,
        user_data: *mut c_void,
        flags: u32,
    ) -> Option<MediaBug> {
        let name = c_string(name);
        let mut bug = ptr::null_mut();
        let status = unsafe {
            sys::switch_core_media_bug_add(
                self.0,
                name.as_ptr(),
                ptr::null(),
                Some(callback),
                user_data,
                0,
                flags,
                &mut bug,
            )
        };
        (status == STATUS_SUCCESS).then(|| unsafe { MediaBug::from_raw(bug) })
    }

    /// Removes the bug (running CLOSE synchronously) if still attached; returns `false` if gone.
    ///
    /// # Safety
    /// `bug` must have been attached to this session, because FreeSWITCH dereferences it before
    /// checking that it belongs here.
    pub unsafe fn remove_media_bug(&self, bug: MediaBug) -> bool {
        // Bugs are allocated from the session pool, so the pointer stays readable while locked.
        let mut raw = bug.as_ptr();
        unsafe { sys::switch_core_media_bug_remove(self.0, &mut raw) == STATUS_SUCCESS }
    }

    /// Fires a `SWITCH_EVENT_CUSTOM` event populated with this session's channel data.
    pub fn fire_custom(&self, subclass: &CStr, headers: &[(&CStr, &str)], body: Option<&str>) {
        unsafe {
            let mut event = ptr::null_mut();
            let created = sys::switch_event_create_subclass_detailed(
                c"mod_audio_fork".as_ptr(),
                c"fire_custom".as_ptr(),
                0,
                &mut event,
                sys::switch_event_types_t::SWITCH_EVENT_CUSTOM,
                subclass.as_ptr(),
            );
            assert_eq!(
                created,
                STATUS_SUCCESS,
                "creating event {}",
                subclass.to_string_lossy()
            );
            sys::switch_channel_event_set_data(self.channel(), event);
            for (name, value) in headers {
                let value = c_string(value);
                sys::switch_event_add_header_string(
                    event,
                    sys::switch_stack_t::SWITCH_STACK_BOTTOM,
                    name.as_ptr(),
                    value.as_ptr(),
                );
            }
            if let Some(body) = body {
                let body = c_string(body);
                sys::switch_event_add_body(event, c"%s".as_ptr(), body.as_ptr());
            }
            sys::switch_event_fire_detailed(
                c"mod_audio_fork".as_ptr(),
                c"fire_custom".as_ptr(),
                0,
                &mut event,
                ptr::null_mut(),
            );
            // FreeSWITCH clears `event` when firing succeeds and leaves it non-null on failure.
            if !event.is_null() {
                sys::switch_event_destroy(&mut event);
            }
        }
    }

    fn channel(&self) -> *mut sys::switch_channel_t {
        unsafe { sys::switch_core_session_get_channel(self.0) }
    }
}
