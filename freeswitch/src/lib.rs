//! Thin safe wrapper and generated bindings (`sys`) for the FreeSWITCH core symbols called by
//! `mod_audio_fork` (`docs/rust-rebuild-plan.md`).

mod bug;
mod guard;
mod log;
mod module;
mod resample;
mod session;

/// Raw bindgen output for the allowlisted FreeSWITCH C headers.
#[allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    dead_code,
    unsafe_op_in_unsafe_fn,
    clippy::all
)]
pub mod sys {
    include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
}

pub use bug::{
    ABC_CLOSE, ABC_READ, ABC_WRITE_REPLACE, BugCallback, FALSE, MediaBug, SMBF_READ_STREAM,
    SMBF_STEREO, SMBF_WRITE_REPLACE, SMBF_WRITE_STREAM, TRUE,
};
pub use guard::{guard, guard_with, panic_message};
pub use log::{LOG_CRIT, LOG_DEBUG, LOG_ERROR, LOG_INFO, LOG_NOTICE, LOG_WARNING, LogLevel, log};
pub use module::{
    ApiFunction, ModuleInterface, STATUS_FALSE, STATUS_SUCCESS, Status, Stream, free_subclass,
    reserve_subclass, separate_string,
};
pub use resample::Resampler;
pub use session::Session;
