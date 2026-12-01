//! Module registration, API command streams, token splitting, and custom event subclasses.

use std::ffi::{CStr, c_char};
use std::ptr;

use crate::log::c_string;
use crate::sys;

pub use sys::switch_status_t::Type as Status;
pub use sys::switch_status_t::{
    SWITCH_STATUS_FALSE as STATUS_FALSE, SWITCH_STATUS_SUCCESS as STATUS_SUCCESS,
};

/// Owner name used when reserving and freeing custom event subclasses; both calls must match.
const SUBCLASS_OWNER: &CStr = c"mod_audio_fork";

pub type ApiFunction = unsafe extern "C" fn(
    cmd: *const c_char,
    session: *mut sys::switch_core_session_t,
    stream: *mut sys::switch_stream_handle_t,
) -> Status;

/// Module interface allocated by FreeSWITCH during `load`; interfaces attached to it live until unload.
#[derive(Debug)]
pub struct ModuleInterface(*mut sys::switch_loadable_module_interface_t);

impl ModuleInterface {
    /// # Safety
    /// `pool` must be the memory pool FreeSWITCH passed to the module's `load` entry point.
    pub unsafe fn create(pool: *mut sys::switch_memory_pool_t, name: &'static CStr) -> Self {
        let raw =
            unsafe { sys::switch_loadable_module_create_module_interface(pool, name.as_ptr()) };
        assert!(
            !raw.is_null(),
            "switch_loadable_module_create_module_interface failed"
        );
        ModuleInterface(raw)
    }

    pub fn as_ptr(&self) -> *mut sys::switch_loadable_module_interface_t {
        self.0
    }

    /// Registers an API command. The strings are `'static` because FreeSWITCH keeps the pointers
    /// until the module unloads.
    pub fn add_api(
        &self,
        name: &'static CStr,
        desc: &'static CStr,
        syntax: &'static CStr,
        function: ApiFunction,
    ) {
        unsafe {
            let api = sys::switch_loadable_module_create_interface(
                self.0,
                sys::switch_module_interface_name_t::SWITCH_API_INTERFACE,
            ) as *mut sys::switch_api_interface_t;
            assert!(
                !api.is_null(),
                "switch_loadable_module_create_interface failed"
            );
            (*api).interface_name = name.as_ptr();
            (*api).desc = desc.as_ptr();
            (*api).syntax = syntax.as_ptr();
            (*api).function = Some(function);
        }
    }
}

/// Reply stream passed to a FreeSWITCH API command callback.
#[derive(Debug)]
pub struct Stream(*mut sys::switch_stream_handle_t);

impl Stream {
    /// # Safety
    /// `raw` must be the stream pointer FreeSWITCH passed to the running API callback.
    pub unsafe fn from_raw(raw: *mut sys::switch_stream_handle_t) -> Self {
        Stream(raw)
    }

    pub fn write(&mut self, text: &str) {
        let text = c_string(text);
        unsafe {
            let write = (*self.0)
                .write_function
                .expect("stream without write_function");
            write(self.0, c"%s".as_ptr(), text.as_ptr());
        }
    }
}

/// Splits an API argument line with FreeSWITCH's rules (`'` quotes, `\` escapes, up to `max`
/// tokens with the final token absorbing the remainder).
pub fn separate_string(input: &CStr, delim: u8, max: usize) -> Vec<String> {
    let mut buf = input.to_bytes_with_nul().to_vec();
    let mut tokens: Vec<*mut c_char> = vec![ptr::null_mut(); max];
    let n = unsafe {
        sys::switch_separate_string(
            buf.as_mut_ptr() as *mut c_char,
            delim as c_char,
            tokens.as_mut_ptr(),
            max as u32,
        )
    };
    tokens[..n as usize]
        .iter()
        .map(|&t| unsafe { CStr::from_ptr(t) }.to_string_lossy().into_owned())
        .collect()
}

/// Reserves a custom event subclass; returns `false` if another module already owns it.
pub fn reserve_subclass(name: &CStr) -> bool {
    unsafe {
        sys::switch_event_reserve_subclass_detailed(SUBCLASS_OWNER.as_ptr(), name.as_ptr())
            == STATUS_SUCCESS
    }
}

/// Frees a custom event subclass; returns `false` when listeners still hold it.
pub fn free_subclass(name: &CStr) -> bool {
    unsafe {
        sys::switch_event_free_subclass_detailed(SUBCLASS_OWNER.as_ptr(), name.as_ptr())
            == STATUS_SUCCESS
    }
}
