//! Panic barriers for `extern "C"` FreeSWITCH callbacks so unwinding never aborts the host
//! process (`docs/rust-rebuild-plan.md`).

use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::log::{LOG_CRIT, log};

/// Runs an `extern "C"` callback body, turning any panic into a CRIT log line and `on_panic`.
pub fn guard<T>(what: &str, on_panic: T, f: impl FnOnce() -> T) -> T {
    guard_with(what, |_| on_panic, f)
}

/// Like [`guard`], passing the extracted panic message to `on_panic`.
pub fn guard_with<T>(what: &str, on_panic: impl FnOnce(&str) -> T, f: impl FnOnce() -> T) -> T {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => v,
        Err(payload) => {
            let message = panic_message(&*payload);
            log(
                LOG_CRIT,
                None,
                file!(),
                line!(),
                &format!("panic in {what}: {message}"),
            );
            on_panic(message)
        }
    }
}

/// Extracts the message of a caught panic, or a placeholder when the payload is not a string.
pub fn panic_message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("(non-string panic payload)")
}
