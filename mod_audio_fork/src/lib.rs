//! FreeSWITCH `cdylib` glue for `mod_audio_fork` (`docs/rust-rebuild-plan.md`).
//!
//! Exports `mod_audio_fork_module_interface` for FreeSWITCH to load, delegates module lifecycle
//! and fork state to [`registry`], `uuid_audio_fork` handling to [`api`], media callbacks to
//! [`bug`], FreeSWITCH host ports to [`host`], and tracing integration to [`log`].

mod api;
mod bug;
mod host;
mod log;
mod registry;

use freeswitch::{STATUS_SUCCESS, Status, sys};

/// Module entry table looked up by FreeSWITCH under the symbol `mod_audio_fork_module_interface`.
#[unsafe(no_mangle)]
pub static mod_audio_fork_module_interface: sys::switch_loadable_module_function_table_t =
    sys::switch_loadable_module_function_table_t {
        switch_api_version: sys::SWITCH_API_VERSION as i32,
        load: Some(load),
        shutdown: Some(shutdown),
        runtime: None,
        flags: 0,
    };

unsafe extern "C" fn load(
    module_interface: *mut *mut sys::switch_loadable_module_interface_t,
    pool: *mut sys::switch_memory_pool_t,
) -> Status {
    freeswitch::guard(
        "load",
        sys::switch_status_t::SWITCH_STATUS_TERM,
        || unsafe { registry::load(module_interface, pool) },
    )
}

unsafe extern "C" fn shutdown() -> Status {
    freeswitch::guard("shutdown", STATUS_SUCCESS, registry::shutdown)
}
