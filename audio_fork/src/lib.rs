//! The `mod_audio_fork` core, independent of FreeSWITCH types.
//!
//! Design decisions live in `docs/rust-rebuild-plan.md` and test tiers in `docs/testing-plan.md`.
//! The `mod_audio_fork` crate turns FreeSWITCH callbacks into calls on this crate.

pub mod api;
pub mod events;
pub mod fork;
pub mod playout;
mod socket;
