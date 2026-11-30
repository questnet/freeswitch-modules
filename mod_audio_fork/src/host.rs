//! FreeSWITCH implementations of the core's [`Host`] and [`Resample`] ports.

use audio_fork::fork::{Event, ForkId, Host, Resample};
use freeswitch::{Resampler, Session};
use tracing::debug;

use crate::registry;

/// Module-wide host used by the shared event queue to fire custom FreeSWITCH events.
#[derive(Debug)]
pub struct FsHost;

impl Host for FsHost {
    fn fire(&self, fork: &ForkId, event: Event) {
        fire_event(fork, event);
    }

    fn break_playback(&self, session: &str) {
        break_session_playback(session);
    }

    fn end(&self, _fork: &ForkId) {
        unreachable!("the shared event queue never ends forks")
    }
}

/// Per-fork host carrying the fork's registry serial so task-panic teardown only removes this fork.
#[derive(Debug)]
pub struct ForkHost {
    serial: u64,
}

impl ForkHost {
    pub fn new(serial: u64) -> Self {
        ForkHost { serial }
    }
}

impl Host for ForkHost {
    fn fire(&self, fork: &ForkId, event: Event) {
        fire_event(fork, event);
    }

    fn break_playback(&self, session: &str) {
        break_session_playback(session);
    }

    fn end(&self, fork: &ForkId) {
        registry::end_fork(fork, self.serial);
    }
}

/// Adapter exposing FreeSWITCH's speex resampler through `audio_fork`'s [`Resample`] trait.
#[derive(Debug)]
pub struct FsResampler(pub Resampler);

impl Resample for FsResampler {
    fn process(&mut self, input: &[i16], output: &mut Vec<i16>) {
        self.0.process(input, output);
    }
}

fn fire_event(fork: &ForkId, event: Event) {
    // A hung-up session cannot be located and has nobody left to receive the event.
    let Some(session) = Session::locate(&fork.session) else {
        return;
    };
    let body = event.body();
    debug!(session = %fork.session, "{fork}: firing {}", event.subclass().to_string_lossy());
    session.fire_custom(
        event.subclass(),
        &[(c"Audio-Fork-Bugname", &fork.bugname)],
        body.as_deref(),
    );
}

fn break_session_playback(session: &str) {
    if let Some(session) = Session::locate(session) {
        session.set_break();
    }
}
