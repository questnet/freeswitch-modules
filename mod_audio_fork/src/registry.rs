//! Module lifecycle (`load` / `shutdown`), global tokio runtime, shared event queue, and live fork
//! registry.

use std::collections::HashMap;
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
use crate::host::FsHost;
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
static SERIAL: AtomicU64 = AtomicU64::new(0);

/// Result of recording a newly attached media bug in the registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachOutcome {
    /// The bug is active and registered under its serial.
    Attached,
    /// Unload started or the socket task already died before attach finished; remove the bug now.
    RemoveNow(&'static str),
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
    handle: ForkHandle,
    slot: BugSlot,
}

/// Lifecycle of the FreeSWITCH media bug associated with a registered fork.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BugSlot {
    /// Registered before `switch_core_media_bug_add` has returned.
    Starting,
    /// Attached to the channel with this FreeSWITCH media bug handle.
    Attached(MediaBug),
    /// The socket task panicked before `add_media_bug` returned; `start_fork` must remove it.
    TaskPanicked,
}

/// Initializes logging, reserves event subclasses, starts the runtime and queue, and registers
/// `uuid_audio_fork`.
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
    *EVENTS.lock() = Some(EventQueue::start(Arc::new(FsHost), runtime.handle()));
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
            .filter_map(|(id, e)| match e.slot {
                BugSlot::Attached(bug) => Some((id.clone(), bug)),
                BugSlot::Starting | BugSlot::TaskPanicked => None,
            })
            .collect()
    };
    for (id, bug) in bugs {
        if let Some(session) = Session::locate(&id.session) {
            session.remove_media_bug(bug);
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

pub fn next_serial() -> u64 {
    SERIAL.fetch_add(1, Ordering::Relaxed)
}

/// Checks that the module is loaded, not unloading, and has no active fork with `id`.
pub fn check_can_start(id: &ForkId) -> Result<(), String> {
    let guard = REGISTRY.lock();
    let Some(registry) = guard.as_ref() else {
        return Err(format!("{id}: the module is not loaded"));
    };
    if registry.unloading {
        return Err(format!("{id}: the module is unloading"));
    }
    if registry.forks.contains_key(id) {
        return Err(format!("{id}: bug already attached"));
    }
    Ok(())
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

/// Reserves `id` in the registry before `add_media_bug` so an immediate CLOSE finds the entry.
pub fn register(id: ForkId, serial: u64, handle: ForkHandle) -> Result<(), String> {
    let mut guard = REGISTRY.lock();
    let Some(registry) = guard.as_mut() else {
        return Err(format!("{id}: the module is not loaded"));
    };
    if registry.unloading {
        return Err(format!("{id}: the module is unloading"));
    }
    if registry.forks.contains_key(&id) {
        return Err(format!("{id}: bug already attached"));
    }
    if handle.is_ended() {
        return Err(format!("{id}: fork ended before attaching"));
    }
    registry.forks.insert(
        id,
        Entry {
            serial,
            handle,
            slot: BugSlot::Starting,
        },
    );
    Ok(())
}

/// Records `bug` once `add_media_bug` succeeds, or tells the caller to remove it immediately if
/// unload began or the socket task died meanwhile.
pub fn mark_attached(id: &ForkId, serial: u64, bug: MediaBug) -> AttachOutcome {
    let mut guard = REGISTRY.lock();
    let Some(registry) = guard.as_mut() else {
        return AttachOutcome::RemoveNow("the module is unloading");
    };
    let Some(entry) = registry.forks.get_mut(id).filter(|e| e.serial == serial) else {
        // CLOSE already ran and unregistered this fork.
        return if registry.unloading {
            AttachOutcome::RemoveNow("the module is unloading")
        } else {
            AttachOutcome::Attached
        };
    };
    if registry.unloading {
        entry.slot = BugSlot::Attached(bug);
        return AttachOutcome::RemoveNow("the module is unloading");
    }
    if matches!(entry.slot, BugSlot::TaskPanicked) || entry.handle.is_ended() {
        entry.slot = BugSlot::Attached(bug);
        return AttachOutcome::RemoveNow("socket task ended during start");
    }
    entry.slot = BugSlot::Attached(bug);
    AttachOutcome::Attached
}

pub fn lookup_for_stop(id: &ForkId) -> Result<(ForkHandle, MediaBug), String> {
    let guard = REGISTRY.lock();
    let Some(registry) = guard.as_ref() else {
        return Err(format!("{id}: the module is not loaded"));
    };
    let entry = registry
        .forks
        .get(id)
        .ok_or_else(|| format!("{id}: no such fork"))?;
    let BugSlot::Attached(bug) = entry.slot else {
        return Err(format!("{id}: still starting"));
    };
    Ok((entry.handle.clone(), bug))
}

pub fn lookup_handle(id: &ForkId) -> Result<ForkHandle, String> {
    let guard = REGISTRY.lock();
    let Some(registry) = guard.as_ref() else {
        return Err(format!("{id}: the module is not loaded"));
    };
    registry
        .forks
        .get(id)
        .map(|e| e.handle.clone())
        .ok_or_else(|| format!("{id}: no such fork"))
}

/// Removes the bug of the specific fork instance (`id`, `serial`) after its socket task panicked.
pub fn end_fork(id: &ForkId, serial: u64) {
    let bug = {
        let mut guard = REGISTRY.lock();
        let Some(registry) = guard.as_mut() else {
            return;
        };
        let Some(entry) = registry.forks.get_mut(id).filter(|e| e.serial == serial) else {
            return;
        };
        match entry.slot {
            BugSlot::Attached(bug) => Some(bug),
            BugSlot::Starting => {
                entry.slot = BugSlot::TaskPanicked;
                None
            }
            BugSlot::TaskPanicked => None,
        }
    };
    if let (Some(bug), Some(session)) = (bug, Session::locate(&id.session)) {
        session.remove_media_bug(bug);
    }
}

/// Removes the fork's registry entry at CLOSE unless a newer fork already replaced it.
pub fn unregister(id: &ForkId, serial: u64) {
    let mut guard = REGISTRY.lock();
    let Some(registry) = guard.as_mut() else {
        return;
    };
    if registry.forks.get(id).is_some_and(|e| e.serial == serial) {
        registry.forks.remove(id);
    }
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
