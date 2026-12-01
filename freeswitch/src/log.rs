//! Logging and NUL-safe string conversion helpers for FreeSWITCH FFI calls.

use std::ffi::{CString, c_int};
use std::ptr;

use crate::sys;

pub use sys::switch_log_level_t::Type as LogLevel;
pub use sys::switch_log_level_t::{
    SWITCH_LOG_CRIT as LOG_CRIT, SWITCH_LOG_DEBUG as LOG_DEBUG, SWITCH_LOG_ERROR as LOG_ERROR,
    SWITCH_LOG_INFO as LOG_INFO, SWITCH_LOG_NOTICE as LOG_NOTICE,
    SWITCH_LOG_WARNING as LOG_WARNING,
};

/// Writes one line to the FreeSWITCH log, optionally tagged with a session UUID.
pub fn log(level: LogLevel, uuid: Option<&str>, file: &str, line: u32, msg: &str) {
    let file = c_string(file);
    let uuid = uuid.map(c_string);
    let msg = c_string(msg);
    unsafe {
        sys::switch_log_printf(
            sys::switch_text_channel_t::SWITCH_CHANNEL_ID_LOG,
            file.as_ptr(),
            c"mod_audio_fork".as_ptr(),
            line as c_int,
            uuid.as_ref().map_or(ptr::null(), |u| u.as_ptr()),
            level,
            c"%s\n".as_ptr(),
            msg.as_ptr(),
        );
    }
}

/// Converts text for FreeSWITCH C APIs, truncating at the first NUL byte so logging and events
/// never fail on untrusted text.
pub fn c_string(s: &str) -> CString {
    let end = s.find('\0').unwrap_or(s.len());
    CString::new(&s[..end]).unwrap()
}
