//! Module lifecycle (`load` / `shutdown`), global tokio runtime, shared event queue, and live fork
//! registry.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use audio_fork::events::EventQueue;
use audio_fork::fork::{ForkHandle, ForkId, PendingFork, SUBCLASSES};
use freeswitch::{MediaBug, ModuleInterface, STATUS_SUCCESS, Session, Status, sys};
use parking_lot::{Condvar, Mutex};
use tokio::runtime::{Handle, Runtime};
use tracing::{error, info};

use crate::api;
use crate::host::FsEvents;
use crate::log;

/// Maximum time `shutdown` waits for FreeSWITCH to run CLOSE on calls that are already hanging up.
const UNLOAD_WAIT: Duration = Duration::from_secs(10);
/// Maximum time `shutdown` waits for the tokio runtime to stop after all bugs are closed.
const RUNTIME_SHUTDOWN_WAIT: Duration = Duration::from_secs(5);

/// Live module state holding the runtime, event queue, and active fork table. It is `None` while
/// the module is unloaded.
static MODULE: Mutex<Option<Module>> = Mutex::new(None);
/// Notified when `unregister` drains the last active fork during module unload.
static CLOSED: Condvar = Condvar::new();

/// Result of recording a newly attached media bug in the registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachOutcome {
    /// The bug is active and registered under its serial, or already closed during attach.
    Attached,
    /// Unload started while the media bug was being added. Remove the bug immediately.
    RemoveNow,
}

/// Initializes the module on FreeSWITCH load so `uuid_audio_fork` commands and custom events can
/// run.
///
/// # Safety
/// `module_interface` and `pool` must be the pointers FreeSWITCH passed to the module `load` hook.
pub unsafe fn load(
    module_interface: *mut *mut sys::switch_loadable_module_interface_t,
    pool: *mut sys::switch_memory_pool_t,
) -> Status {
    log::install();
    let interface = unsafe { ModuleInterface::create(pool, c"mod_audio_fork") };
    unsafe { *module_interface = interface.as_ptr() };
    for (i, name) in SUBCLASSES.iter().enumerate() {
        if !freeswitch::reserve_subclass(name) {
            error!("cannot reserve event subclass {}", name.to_string_lossy());
            for reserved in &SUBCLASSES[..i] {
                freeswitch::free_subclass(reserved);
            }
            return sys::switch_status_t::SWITCH_STATUS_TERM;
        }
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .thread_name("mod_audio_fork")
        .enable_all()
        .build()
        .expect("building the tokio runtime");
    let events = EventQueue::start(Arc::new(FsEvents), runtime.handle());
    *MODULE.lock() = Some(Module {
        services: Some(Services { runtime, events }),
        forks: Forks::default(),
    });
    interface.add_api(c"uuid_audio_fork", c"audio_fork API", api::SYNTAX, api::api);
    info!("mod_audio_fork loaded");
    STATUS_SUCCESS
}

/// Removes all attached bugs, waits for their CLOSE callbacks, shuts down the runtime while the
/// registry is still intact for finishing supervisor tasks, and frees event subclasses.
pub fn shutdown() -> Status {
    // FreeSWITCH must not call into this library after it is unmapped, so remove every bug first.
    let bugs: Vec<(ForkId, MediaBug)> = {
        let mut guard = MODULE.lock();
        let Some(module) = guard.as_mut() else {
            return STATUS_SUCCESS;
        };
        module.forks.unloading = true;
        module.forks.attached_bugs()
    };
    for (id, bug) in bugs {
        if let Some(session) = Session::locate(&id.session) {
            // SAFETY: `bug` was attached to `id.session`, whose pool stays alive under `session`.
            unsafe { session.remove_media_bug(bug) };
        }
    }
    // Calls already hanging up cannot be located; FreeSWITCH closes their bugs shortly.
    wait_for_closes();
    // Stop queued events and worker tasks before clearing `MODULE` so finishing supervisors never
    // observe an unloaded registry.
    let Services { runtime, events } = MODULE
        .lock()
        .as_mut()
        .expect("module stays present until shutdown clears it")
        .services
        .take()
        .expect("shutdown takes module services once");
    drop(events);
    runtime.shutdown_timeout(RUNTIME_SHUTDOWN_WAIT);
    *MODULE.lock() = None;
    for name in SUBCLASSES {
        freeswitch::free_subclass(name);
    }
    info!("mod_audio_fork unloaded");
    STATUS_SUCCESS
}

/// Checks that the module is loaded, not unloading, and has no active fork with `id`.
pub fn check_can_start(id: &ForkId) -> Result<(), String> {
    let guard = MODULE.lock();
    let Some(module) = guard.as_ref() else {
        return Err(format!("{id}: the module is not loaded"));
    };
    module.forks.ensure_can_start(id)
}

/// Reserves `id` under a fresh serial and clones the live runtime handle and event queue in one
/// lock acquisition so `add_media_bug` cannot race duplicate starts or module unload.
pub fn reserve(id: ForkId) -> Result<(u64, Handle, EventQueue), String> {
    let mut guard = MODULE.lock();
    let Some(module) = guard.as_mut() else {
        return Err(format!("{id}: the module is not loaded"));
    };
    module.forks.ensure_can_start(&id)?;
    let services = module
        .services
        .as_ref()
        .expect("non-unloading module holds live services");
    let runtime = services.runtime.handle().clone();
    let events = services.events.clone();
    let serial = module.forks.reserve(id);
    Ok((serial, runtime, events))
}

/// Records `bug` and spawns `pending` under the module lock so unload cannot race ahead of spawn.
///
/// If unload began while `add_media_bug` was in flight, `pending` is dropped without spawning and
/// `RemoveNow` tells the caller to remove `bug` immediately.
pub fn attach(
    id: &ForkId,
    serial: u64,
    handle: ForkHandle,
    bug: MediaBug,
    pending: PendingFork,
) -> AttachOutcome {
    let mut guard = MODULE.lock();
    let Some(module) = guard.as_mut() else {
        return AttachOutcome::RemoveNow;
    };
    match module.forks.attach(id, serial, handle, bug) {
        AttachDecision::Spawn => {
            pending.spawn();
            AttachOutcome::Attached
        }
        AttachDecision::AlreadyClosed => AttachOutcome::Attached,
        AttachDecision::RemoveNow => AttachOutcome::RemoveNow,
    }
}

/// Returns the control handle and media bug for an attached fork, failing if it does not exist or
/// is still inside `add_media_bug`.
pub fn lookup(id: &ForkId) -> Result<(ForkHandle, MediaBug), String> {
    let guard = MODULE.lock();
    let Some(module) = guard.as_ref() else {
        return Err(format!("{id}: the module is not loaded"));
    };
    module.forks.lookup(id)
}

/// Removes the bug of the specific fork instance (`id`, `serial`) after its socket task panicked.
pub fn end_fork(id: &ForkId, serial: u64) {
    let bug = {
        let guard = MODULE.lock();
        guard
            .as_ref()
            .and_then(|module| module.forks.attached_bug(id, serial))
    };
    if let (Some(bug), Some(session)) = (bug, Session::locate(&id.session)) {
        // SAFETY: `bug` was attached to `id.session`, whose pool stays alive under `session`.
        unsafe { session.remove_media_bug(bug) };
    }
}

/// Removes the fork's registry entry at CLOSE or failed bug attach unless a newer fork replaced it.
pub fn unregister(id: &ForkId, serial: u64) {
    let mut guard = MODULE.lock();
    if let Some(module) = guard.as_mut()
        && module.forks.unregister(id, serial)
    {
        CLOSED.notify_all();
    }
}

/// Live resources owned while the module is loaded so `MODULE` synchronizes lifecycle transitions.
#[derive(Debug)]
struct Module {
    /// Live tokio runtime and event queue. They are `None` only while `shutdown` is stopping the
    /// runtime without holding `MODULE`.
    services: Option<Services>,
    forks: Forks,
}

#[derive(Debug)]
struct Services {
    runtime: Runtime,
    events: EventQueue,
}

/// In-memory table of reserved and attached forks, kept independent of FreeSWITCH and Tokio for
/// direct unit testing.
#[derive(Debug, Default)]
struct Forks {
    entries: HashMap<ForkId, Entry>,
    /// Monotonic serial generator distinguishing fork instances that reuse the same `ForkId`.
    next_serial: u64,
    /// Set at unload so no new forks can register while remaining bugs drain.
    unloading: bool,
}

#[derive(Debug)]
struct Entry {
    serial: u64,
    state: EntryState,
}

/// Lifecycle of a fork entry from slot reservation through media bug attachment.
#[derive(Debug)]
enum EntryState {
    /// Reserved while `add_media_bug` is in flight. No socket task has been spawned yet.
    Starting,
    /// Media bug is attached to the channel with its live control handle.
    Attached { handle: ForkHandle, bug: MediaBug },
}

/// Action [`attach`] must take after updating [`Forks`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachDecision {
    /// Entry transitioned to `Attached` while active. Spawn the prepared socket task now.
    Spawn,
    /// `ABC_CLOSE` already unregistered this fork during `add_media_bug`. Skip spawning.
    AlreadyClosed,
    /// Unload started while `add_media_bug` ran. Skip spawning and remove the bug immediately.
    RemoveNow,
}

impl Forks {
    fn ensure_can_start(&self, id: &ForkId) -> Result<(), String> {
        if self.unloading {
            return Err(format!("{id}: the module is unloading"));
        }
        if self.entries.contains_key(id) {
            return Err(format!("{id}: bug already attached"));
        }
        Ok(())
    }

    fn reserve(&mut self, id: ForkId) -> u64 {
        let serial = self.next_serial;
        self.next_serial += 1;
        self.entries.insert(
            id,
            Entry {
                serial,
                state: EntryState::Starting,
            },
        );
        serial
    }

    fn attach(
        &mut self,
        id: &ForkId,
        serial: u64,
        handle: ForkHandle,
        bug: MediaBug,
    ) -> AttachDecision {
        let Some(entry) = self.entries.get_mut(id).filter(|e| e.serial == serial) else {
            // CLOSE already ran and unregistered this fork (pinned by
            // `attach_after_immediate_close_skips_spawn`).
            return AttachDecision::AlreadyClosed;
        };
        assert!(
            matches!(entry.state, EntryState::Starting),
            "attaching a fork that is not starting"
        );
        if self.unloading {
            // Keep the entry in `Starting` so `lookup` rejects it while `wait_for_closes` waits
            // for `remove_media_bug` to run CLOSE (pinned by
            // `attach_while_unloading_requests_removal_without_spawning`).
            return AttachDecision::RemoveNow;
        }
        entry.state = EntryState::Attached { handle, bug };
        AttachDecision::Spawn
    }

    fn lookup(&self, id: &ForkId) -> Result<(ForkHandle, MediaBug), String> {
        let entry = self
            .entries
            .get(id)
            .ok_or_else(|| format!("{id}: no such fork"))?;
        match &entry.state {
            EntryState::Attached { handle, bug } => Ok((handle.clone(), *bug)),
            EntryState::Starting => Err(format!("{id}: still starting")),
        }
    }

    fn attached_bug(&self, id: &ForkId, serial: u64) -> Option<MediaBug> {
        match self
            .entries
            .get(id)
            .filter(|e| e.serial == serial)
            .map(|e| &e.state)
        {
            Some(EntryState::Attached { bug, .. }) => Some(*bug),
            None => None,
            Some(EntryState::Starting) => {
                unreachable!("end_fork called before the socket task was spawned")
            }
        }
    }

    fn attached_bugs(&self) -> Vec<(ForkId, MediaBug)> {
        self.entries
            .iter()
            .filter_map(|(id, entry)| match entry.state {
                EntryState::Attached { bug, .. } => Some((id.clone(), bug)),
                EntryState::Starting => None,
            })
            .collect()
    }

    /// Removes `(id, serial)` if present and returns whether the table just became empty during
    /// unload so the caller can wake `wait_for_closes` (pinned by
    /// `unregister_notifies_only_when_last_fork_closes_during_unload`).
    fn unregister(&mut self, id: &ForkId, serial: u64) -> bool {
        if self.entries.get(id).is_some_and(|e| e.serial == serial) {
            self.entries.remove(id);
            return self.unloading && self.entries.is_empty();
        }
        false
    }
}

fn wait_for_closes() {
    let deadline = Instant::now() + UNLOAD_WAIT;
    let mut guard = MODULE.lock();
    loop {
        let left = guard
            .as_ref()
            .expect("module stays present until shutdown clears it")
            .forks
            .entries
            .len();
        if left == 0 {
            return;
        }
        if CLOSED.wait_until(&mut guard, deadline).timed_out() {
            let left = guard
                .as_ref()
                .expect("module stays present until shutdown clears it")
                .forks
                .entries
                .len();
            if left > 0 {
                error!(target: "crit", "unloading with {left} forks still attached");
            }
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ptr;

    use audio_fork::api::{Capture, CaptureRate, Direction, Mix};
    use audio_fork::events::EventSink;
    use audio_fork::fork::{Config, Event, Fork, Host, Resamplers, Timeouts};

    use super::*;

    #[test]
    fn attach_while_unloading_requests_removal_without_spawning() {
        let (_rt, id, handle) = prepared_handle("s-unload");
        let mut forks = Forks::default();
        let serial = forks.reserve(id.clone());
        forks.unloading = true;

        let bug = MediaBug::from_raw(ptr::dangling_mut());
        assert_eq!(
            forks.attach(&id, serial, handle, bug),
            AttachDecision::RemoveNow
        );
        assert!(forks.lookup(&id).is_err());
        assert!(forks.unregister(&id, serial));
    }

    #[test]
    fn attach_after_immediate_close_skips_spawn() {
        let (_rt, id, handle) = prepared_handle("s-closed");
        let mut forks = Forks::default();
        let serial = forks.reserve(id.clone());
        assert!(!forks.unregister(&id, serial));

        let bug = MediaBug::from_raw(ptr::dangling_mut());
        assert_eq!(
            forks.attach(&id, serial, handle, bug),
            AttachDecision::AlreadyClosed
        );
    }

    #[test]
    fn unregister_notifies_only_when_last_fork_closes_during_unload() {
        let mut forks = Forks::default();
        let one = ForkId {
            session: "s1".to_string(),
            bugname: "b".to_string(),
        };
        let two = ForkId {
            session: "s2".to_string(),
            bugname: "b".to_string(),
        };
        let s1 = forks.reserve(one.clone());
        // Unregistering the last fork before unload does not signal `CLOSED`.
        assert!(!forks.unregister(&one, s1));

        let s1 = forks.reserve(one.clone());
        let s2 = forks.reserve(two.clone());
        forks.unloading = true;
        // One fork still left after removing `one`.
        assert!(!forks.unregister(&one, s1));
        // Wrong serial must not remove `two`.
        assert!(!forks.unregister(&two, s1));
        // Removing the last live fork during unload signals `CLOSED`.
        assert!(forks.unregister(&two, s2));
    }

    fn prepared_handle(session: &str) -> (Runtime, ForkId, ForkHandle) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let host = Arc::new(NoopHost);
        let events = EventQueue::start(host.clone(), runtime.handle());
        let id = ForkId {
            session: session.to_string(),
            bugname: "bug".to_string(),
        };
        let config = Config {
            id: id.clone(),
            url: "ws://127.0.0.1:1/".parse().unwrap(),
            direction: Direction::Capture(Capture {
                mix: Mix::Mono,
                rate: CaptureRate::try_from(8000).unwrap(),
            }),
            codec_rate: 8000,
            timeouts: Timeouts::default(),
        };
        let (_media, handle, _pending) = Fork::prepare(
            config,
            None,
            host,
            &events,
            Resamplers::default(),
            runtime.handle(),
        );
        (runtime, id, handle)
    }

    #[derive(Debug)]
    struct NoopHost;

    impl EventSink for NoopHost {
        fn fire(&self, _fork: &ForkId, _event: Event) {}
    }

    impl Host for NoopHost {
        fn break_playback(&self, _session: &str) {}

        fn end(&self, _fork: &ForkId) {}
    }
}
