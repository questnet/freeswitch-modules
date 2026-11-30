//! Harness for running `mod_audio_fork` scenarios against a real FreeSWITCH process over ESL
//! (`docs/testing-plan.md#real-fs-tier`).

pub mod audio;
mod freeswitch;
mod runner;

pub use freeswitch::{Call, FreeSwitch, FsEvent, Variant};
pub use runner::{Needs, Scenario, run, with_freeswitch};
