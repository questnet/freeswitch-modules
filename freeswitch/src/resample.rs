//! Safe wrapper around FreeSWITCH's speex resampler (`docs/rust-rebuild-plan.md`).

use std::ffi::c_int;
use std::ptr;

use crate::module::STATUS_SUCCESS;
use crate::sys;

/// Caps `to_rate / from_rate` because `switch_resample_perform_create` allocates its initial output
/// buffer proportionally to that ratio (`8` covers 8 kHz to 64 kHz in <= 128 KB).
const MAX_UPSAMPLE_RATIO: u32 = 8;

/// FreeSWITCH speex resampler for interleaved 16-bit PCM audio.
#[derive(Debug)]
pub struct Resampler {
    raw: *mut sys::switch_audio_resampler_t,
    channels: usize,
}

// SAFETY: Owned exclusively by one fork and mutated by one thread at a time.
unsafe impl Send for Resampler {}

impl Drop for Resampler {
    fn drop(&mut self) {
        unsafe { sys::switch_resample_destroy(&mut self.raw) };
    }
}

impl Resampler {
    /// Creates a resampler from `from_rate` to `to_rate` for `channels` interleaved channels.
    pub fn new(from_rate: u32, to_rate: u32, channels: usize) -> Result<Self, String> {
        if from_rate == 0 || to_rate == 0 || channels == 0 {
            return Err(format!(
                "invalid resampler parameters {from_rate} -> {to_rate} ({channels} ch)"
            ));
        }
        if to_rate / from_rate > MAX_UPSAMPLE_RATIO {
            return Err(format!(
                "unsupported upsample ratio {from_rate} -> {to_rate} (max {MAX_UPSAMPLE_RATIO}x)"
            ));
        }
        let mut raw = ptr::null_mut();
        let status = unsafe {
            sys::switch_resample_perform_create(
                &mut raw,
                from_rate,
                to_rate,
                sys::SWITCH_RECOMMENDED_BUFFER_SIZE,
                sys::SWITCH_RESAMPLE_QUALITY as c_int,
                channels as u32,
                c"mod_audio_fork".as_ptr(),
                c"resampler".as_ptr(),
                0,
            )
        };
        if status != STATUS_SUCCESS || raw.is_null() {
            return Err(format!(
                "creating resampler {from_rate} -> {to_rate} failed (status {status})"
            ));
        }
        Ok(Resampler { raw, channels })
    }

    /// Resamples interleaved `input` samples and appends the result to `output`.
    pub fn process(&mut self, input: &[i16], output: &mut Vec<i16>) {
        let frames = (input.len() / self.channels) as u32;
        if frames == 0 {
            return;
        }
        unsafe {
            // Frame lengths are per channel; FreeSWITCH grows `to` as needed and never writes `input`.
            let out =
                sys::switch_resample_process(self.raw, input.as_ptr() as *mut i16, frames) as usize;
            if out > 0 {
                output.extend_from_slice(std::slice::from_raw_parts(
                    (*self.raw).to,
                    out * self.channels,
                ));
            }
        }
    }
}
