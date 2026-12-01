//! Module lifecycle (`load` / `shutdown`), global tokio runtime, shared event queue, and live fork
//! registry.

use std::collections::HashMap;
use std::mem;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use audio_fork::events::EventQueue;
use audio_fork::fork::{ForkHandle, ForkId, SUBCLASSES};
use freeswitch::{MediaBug, ModuleInterface, STATUS_SUCCESS, Session, Status, sys};
use parking_lot::Mutex;
use tokio::runtime::{Handle, Runtime};
use tracing::{error, info};

use crate::api;
use crate::host::FsEvents;
use crate::log;

/// Maximum time `shutdown` waits for FreeSWITCH to run CLOSE on calls that are already hanging up.
const UNLOAD_WAIT: Duration = Duration::from_secs(10);
/// Maximum time `shutdown` waits for the tokio runtime to stop after all bugs are closed.
const RUNTIME_SHUTDOWN_WAIT: Duration = Duration::from_secs(5);

/// Module-wide multi-threaded tokio runtime; `None` while the module is unloaded.
static RUNTIME: Mutex<Option<Runtime>> = Mutex::new(None);
/// Shared event queue ensuring events from all forks fire in queue order; `None` while unloaded.
static EVENTS: Mutex<Option<EventQueue>> = Mutex::new(None);
/// Live fork table touched only on control commands, CLOSE, and unload; `None` while unloaded.
static REGISTRY: Mutex<Option<Registry>> = Mutex::new(None);
/// Monotonic counter assigning a unique serial to each fork instance across bugname reuse.
static SERIAL: AtomicU64 = AtomicU64::new(0);

/// Result of recording a newly attached media bug in the registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachOutcome {
    /// The bug is active and registered under its serial.
    Attached,
    /// Unload started or the socket task already requested teardown during start; remove the bug.
    RemoveNow(&'static str),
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
    *EVENTS.lock() = Some(EventQueue::start(Arc::new(FsEvents), runtime.handle()));
    *RUNTIME.lock() = Some(runtime);
    *REGISTRY.lock() = Some(Registry::default());
    interface.add_api(c"uuid_audio_fork", c"audio_fork API", api::SYNTAX, api::api);
    info!("mod_audio_fork loaded");
    STATUS_SUCCESS
}

/// Removes all attached bugs, waits for their CLOSE callbacks, shuts down the runtime while the
/// registry is still intact for finishing supervisor tasks, and frees event subclasses.
pub fn shutdown() -> Status {
    // FreeSWITCH must not call into this library after it is unmapped, so remove every bug first.
    let bugs: Vec<(ForkId, MediaBug)> = {
        let mut guard = REGISTRY.lock();
        let Some(registry) = guard.as_mut() else {
            return STATUS_SUCCESS;
        };
        registry.unloading = true;
        registry
            .forks
            .iter()
            .filter_map(|(id, e)| match e.state {
                EntryState::Attached { bug, .. } => Some((id.clone(), bug)),
                EntryState::Reserving { .. } | EntryState::Starting { .. } => None,
            })
            .collect()
    };
    for (id, bug) in bugs {
        if let Some(session) = Session::locate(&id.session) {
            // SAFETY: `bug` was attached to `id.session`, whose pool stays alive under `session`.
            unsafe { session.remove_media_bug(bug) };
        }
    }
    // Calls already hanging up cannot be located; FreeSWITCH closes their bugs shortly.
    wait_for_closes();
    // Stop queued events and worker tasks before clearing the registry so finishing supervisors
    // never observe an unloaded registry.
    *EVENTS.lock() = None;
    if let Some(runtime) = RUNTIME.lock().take() {
        runtime.shutdown_timeout(RUNTIME_SHUTDOWN_WAIT);
    }
    *REGISTRY.lock() = None;
    for name in SUBCLASSES {
        freeswitch::free_subclass(name);
    }
    info!("mod_audio_fork unloaded");
    STATUS_SUCCESS
}

/// Checks that the module is loaded, not unloading, and has no active fork with `id`.
pub fn check_can_start(id: &ForkId) -> Result<(), String> {
    let guard = REGISTRY.lock();
    let Some(registry) = guard.as_ref() else {
        return Err(format!("{id}: the module is not loaded"));
    };
    registry.ensure_can_start(id)
}

/// Clones handles to the live tokio runtime and shared event queue, failing if unloading.
pub fn runtime_and_events() -> Result<(Handle, EventQueue), String> {
    let runtime = RUNTIME
        .lock()
        .as_ref()
        .map(|rt| rt.handle().clone())
        .ok_or_else(|| "the module is unloading".to_string())?;
    let events = EVENTS
        .lock()
        .clone()
        .ok_or_else(|| "the module is unloading".to_string())?;
    Ok((runtime, events))
}

/// Reserves `id` under a fresh serial before `Fork::start` spawns its socket task so any early
/// `end_fork` call or module unload always finds the entry.
pub fn reserve(id: ForkId) -> Result<u64, String> {
    let mut guard = REGISTRY.lock();
    let Some(registry) = guard.as_mut() else {
        return Err(format!("{id}: the module is not loaded"));
    };
    let serial = next_serial();
    registry.reserve(id, serial)?;
    Ok(serial)
}

/// Attaches the control handle to a reserved fork before `add_media_bug`, releasing the entry and
/// returning an error if unload began or `end_fork` was already requested during `Fork::start`.
pub fn set_handle(id: &ForkId, serial: u64, handle: ForkHandle) -> Result<(), &'static str> {
    let mut guard = REGISTRY.lock();
    let Some(registry) = guard.as_mut() else {
        return Err("the module is unloading");
    };
    registry.set_handle(id, serial, handle)
}

/// Records `bug` once `add_media_bug` succeeds, or tells the caller to remove it immediately if
/// unload began or `end_fork` was requested meanwhile.
pub fn mark_attached(id: &ForkId, serial: u64, bug: MediaBug) -> AttachOutcome {
    let mut guard = REGISTRY.lock();
    let Some(registry) = guard.as_mut() else {
        return AttachOutcome::RemoveNow("the module is unloading");
    };
    registry.mark_attached(id, serial, bug)
}

/// Returns the control handle and media bug for `stop`, failing until the bug is attached so
/// `remove_media_bug` always receives a live handle.
pub fn lookup_for_stop(id: &ForkId) -> Result<(ForkHandle, MediaBug), String> {
    let guard = REGISTRY.lock();
    let Some(registry) = guard.as_ref() else {
        return Err(format!("{id}: the module is not loaded"));
    };
    registry.lookup_for_stop(id)
}

/// Returns the control handle for `send_text` and test hooks, accepting forks that are still
/// attaching once `Fork::start` has returned.
pub fn lookup_handle(id: &ForkId) -> Result<ForkHandle, String> {
    let guard = REGISTRY.lock();
    let Some(registry) = guard.as_ref() else {
        return Err(format!("{id}: the module is not loaded"));
    };
    registry.lookup_handle(id)
}

/// Removes the bug of the specific fork instance (`id`, `serial`) after its socket task panicked.
pub fn end_fork(id: &ForkId, serial: u64) {
    let bug = {
        let mut guard = REGISTRY.lock();
        guard
            .as_mut()
            .and_then(|registry| registry.request_end(id, serial))
    };
    if let (Some(bug), Some(session)) = (bug, Session::locate(&id.session)) {
        // SAFETY: `bug` was attached to `id.session`, whose pool stays alive under `session`.
        unsafe { session.remove_media_bug(bug) };
    }
}

/// Removes the fork's registry entry at CLOSE or failed start unless a newer fork replaced it.
pub fn unregister(id: &ForkId, serial: u64) {
    let mut guard = REGISTRY.lock();
    if let Some(registry) = guard.as_mut() {
        registry.unregister(id, serial);
    }
}

#[derive(Debug, Default)]
struct Registry {
    forks: HashMap<ForkId, Entry>,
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
    /// Reserved before `Fork::start` spawns the socket task.
    Reserving { end_requested: bool },
    /// Socket task is running while `add_media_bug` is in flight.
    Starting {
        handle: ForkHandle,
        end_requested: bool,
    },
    /// Media bug is attached to the channel.
    Attached { handle: ForkHandle, bug: MediaBug },
}

impl Registry {
    fn ensure_can_start(&self, id: &ForkId) -> Result<(), String> {
        if self.unloading {
            return Err(format!("{id}: the module is unloading"));
        }
        if self.forks.contains_key(id) {
            return Err(format!("{id}: bug already attached"));
        }
        Ok(())
    }

    fn reserve(&mut self, id: ForkId, serial: u64) -> Result<(), String> {
        self.ensure_can_start(&id)?;
        self.forks.insert(
            id,
            Entry {
                serial,
                state: EntryState::Reserving {
                    end_requested: false,
                },
            },
        );
        Ok(())
    }

    fn set_handle(
        &mut self,
        id: &ForkId,
        serial: u64,
        handle: ForkHandle,
    ) -> Result<(), &'static str> {
        let entry = self
            .forks
            .get_mut(id)
            .filter(|e| e.serial == serial)
            .expect("fork must remain reserved until set_handle");
        let EntryState::Reserving { end_requested } = entry.state else {
            unreachable!("setting handle on a fork that is not reserving");
        };
        if self.unloading {
            self.forks.remove(id);
            return Err("the module is unloading");
        }
        if end_requested {
            self.forks.remove(id);
            return Err("socket task ended during start");
        }
        entry.state = EntryState::Starting {
            handle,
            end_requested: false,
        };
        Ok(())
    }

    fn mark_attached(&mut self, id: &ForkId, serial: u64, bug: MediaBug) -> AttachOutcome {
        let Some(entry) = self.forks.get_mut(id).filter(|e| e.serial == serial) else {
            // CLOSE already ran and unregistered this fork.
            return if self.unloading {
                AttachOutcome::RemoveNow("the module is unloading")
            } else {
                AttachOutcome::Attached
            };
        };
        let prev = mem::replace(
            &mut entry.state,
            EntryState::Reserving {
                end_requested: false,
            },
        );
        let EntryState::Starting {
            handle,
            end_requested,
        } = prev
        else {
            unreachable!("marking attached on a fork that is not starting");
        };
        entry.state = EntryState::Attached { handle, bug };
        if self.unloading {
            return AttachOutcome::RemoveNow("the module is unloading");
        }
        if end_requested {
            return AttachOutcome::RemoveNow("socket task ended during start");
        }
        AttachOutcome::Attached
    }

    fn lookup_for_stop(&self, id: &ForkId) -> Result<(ForkHandle, MediaBug), String> {
        let entry = self
            .forks
            .get(id)
            .ok_or_else(|| format!("{id}: no such fork"))?;
        match &entry.state {
            EntryState::Attached { handle, bug } => Ok((handle.clone(), *bug)),
            EntryState::Reserving { .. } | EntryState::Starting { .. } => {
                Err(format!("{id}: still starting"))
            }
        }
    }

    fn lookup_handle(&self, id: &ForkId) -> Result<ForkHandle, String> {
        let entry = self
            .forks
            .get(id)
            .ok_or_else(|| format!("{id}: no such fork"))?;
        match &entry.state {
            EntryState::Starting { handle, .. } | EntryState::Attached { handle, .. } => {
                Ok(handle.clone())
            }
            EntryState::Reserving { .. } => Err(format!("{id}: still starting")),
        }
    }

    fn request_end(&mut self, id: &ForkId, serial: u64) -> Option<MediaBug> {
        let entry = self.forks.get_mut(id).filter(|e| e.serial == serial)?;
        match &mut entry.state {
            EntryState::Attached { bug, .. } => Some(*bug),
            EntryState::Reserving { end_requested }
            | EntryState::Starting { end_requested, .. } => {
                *end_requested = true;
                None
            }
        }
    }

    fn unregister(&mut self, id: &ForkId, serial: u64) {
        if self.forks.get(id).is_some_and(|e| e.serial == serial) {
            self.forks.remove(id);
        }
    }
}

/// Draws the serial for a new fork so callbacks of an older fork with the same id never touch it.
fn next_serial() -> u64 {
    SERIAL.fetch_add(1, Ordering::Relaxed)
}

fn wait_for_closes() {
    let deadline = Instant::now() + UNLOAD_WAIT;
    loop {
        let left = REGISTRY.lock().as_ref().map_or(0, |r| r.forks.len());
        if left == 0 {
            return;
        }
        if Instant::now() > deadline {
            error!(target: "crit", "unloading with {left} forks still attached");
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use std::ptr;
    use std::sync::mpsc;

    use audio_fork::api::{Capture, CaptureRate, Direction, Mix};
    use audio_fork::events::EventSink;
    use audio_fork::fork::{Config, Event, Fork, Host, MediaSide, Resamplers, Timeouts};

    use super::*;

    #[test]
    fn fast_connect_failed_during_start_still_attaches() {
        let (runtime, id, media, handle, rx) = start_test_fork("s-fast-fail");
        let mut registry = Registry::default();
        registry.reserve(id.clone(), 1).unwrap();

        let event = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected ConnectFailed event");
        assert!(matches!(event, Event::ConnectFailed { .. }), "{event:?}");

        registry
            .set_handle(&id, 1, handle)
            .expect("connect_failed should not abort set_handle");
        let bug = unsafe { MediaBug::from_raw(ptr::dangling_mut()) };
        assert_eq!(
            registry.mark_attached(&id, 1, bug),
            AttachOutcome::Attached,
            "connect_failed should not remove the bug"
        );
        media.on_close();
        registry.unregister(&id, 1);
        drop(runtime);
    }

    #[test]
    fn end_requested_during_reserve_aborts_before_attach() {
        let (runtime, id, media, handle, _rx) = start_test_fork("s-end-reserve");
        let mut registry = Registry::default();
        registry.reserve(id.clone(), 1).unwrap();
        assert_eq!(registry.request_end(&id, 1), None);

        assert_eq!(
            registry.set_handle(&id, 1, handle),
            Err("socket task ended during start")
        );
        assert!(registry.forks.is_empty());
        media.on_close();
        drop(runtime);
    }

    #[test]
    fn end_requested_while_starting_removes_bug_on_attach() {
        let (runtime, id, media, handle, _rx) = start_test_fork("s-end-starting");
        let mut registry = Registry::default();
        registry.reserve(id.clone(), 1).unwrap();
        registry.set_handle(&id, 1, handle).unwrap();
        assert_eq!(registry.request_end(&id, 1), None);

        let bug = unsafe { MediaBug::from_raw(ptr::dangling_mut()) };
        assert_eq!(
            registry.mark_attached(&id, 1, bug),
            AttachOutcome::RemoveNow("socket task ended during start")
        );
        media.on_close();
        registry.unregister(&id, 1);
        drop(runtime);
    }

    fn start_test_fork(
        session: &str,
    ) -> (
        Runtime,
        ForkId,
        MediaSide,
        ForkHandle,
        mpsc::Receiver<Event>,
    ) {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (tx, rx) = mpsc::channel();
        let host = Arc::new(RecordingHost { events: tx });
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
            timeouts: Timeouts {
                connect: Duration::from_millis(5),
                close: Duration::from_millis(50),
            },
        };
        let (media, handle) = Fork::start(
            config,
            None,
            host,
            &events,
            Resamplers::default(),
            runtime.handle(),
        )
        .unwrap();
        (runtime, id, media, handle, rx)
    }

    #[derive(Debug)]
    struct RecordingHost {
        events: mpsc::Sender<Event>,
    }

    impl EventSink for RecordingHost {
        fn fire(&self, _fork: &ForkId, event: Event) {
            let _ = self.events.send(event);
        }
    }

    impl Host for RecordingHost {
        fn break_playback(&self, _session: &str) {}

        fn end(&self, _fork: &ForkId) {}
    }
}
