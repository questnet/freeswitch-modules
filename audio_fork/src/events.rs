//! Events of all forks fired in queue order on a dedicated blocking thread.
//!
//! Neither the bug's CLOSE nor the media thread waits for an event to be created. Running the
//! consumer on a blocking thread ensures a full FreeSWITCH event dispatch queue never stalls
//! tokio's async workers.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use tokio::runtime::Handle;
use tokio::sync::mpsc::{self, Receiver, Sender};
use tracing::error;

use crate::fork::{Event, ForkId, Host, panic_message};

/// FreeSWITCH blocks a fire once its own dispatch queue is full (`switch_queue_push`, 10000 events
/// per dispatch thread); a server that sends events faster is slowed down much earlier here.
const CAPACITY: usize = 1024;

/// Cloneable sender into the shared event queue.
#[derive(Debug, Clone)]
pub struct EventQueue {
    tx: Sender<(ForkId, Event)>,
}

impl EventQueue {
    /// Starts the blocking consumer on `runtime`. It stops once every clone of the queue is dropped.
    pub fn start(host: Arc<dyn Host>, runtime: &Handle) -> Self {
        let (tx, rx) = mpsc::channel(CAPACITY);
        runtime.spawn_blocking(move || fire_in_order(host, rx));
        EventQueue { tx }
    }

    /// Waits for room so the socket task of a flooding server stops reading from it.
    pub(crate) async fn fire(&self, fork: ForkId, event: Event) {
        // Fails only once the queue consumer has ended at unload, when nobody is left to notify.
        let _ = self.tx.send((fork, event)).await;
    }
}

fn fire_in_order(host: Arc<dyn Host>, mut rx: Receiver<(ForkId, Event)>) {
    while let Some((fork, event)) = rx.blocking_recv() {
        let subclass = event.subclass();
        // Contain panics per event so one bad fire cannot stop events for every other fork.
        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| host.fire(&fork, event))) {
            let message = panic_message(payload);
            error!(target: "crit", session = %fork.session, "{fork}: firing {} panicked: {message}", subclass.to_string_lossy());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, mpsc as std_mpsc};
    use std::time::Duration;

    use tokio::time;

    use super::*;

    #[tokio::test]
    async fn blocking_host_fire_does_not_starve_async_tasks() {
        let (tx, rx) = std_mpsc::channel();
        let host = Arc::new(BlockingFire {
            rx: Mutex::new(Some(rx)),
            unblocked: AtomicBool::new(false),
        });
        let queue = EventQueue::start(host.clone(), &Handle::current());
        let fork = ForkId {
            session: "session".to_string(),
            bugname: "bug".to_string(),
        };
        queue.fire(fork, Event::Connect).await;
        let release = tokio::spawn(async move {
            time::sleep(Duration::from_millis(20)).await;
            let _ = tx.send(());
        });
        release.await.unwrap();
        for _ in 0..50 {
            if host.unblocked.load(Ordering::Acquire) {
                break;
            }
            time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            host.unblocked.load(Ordering::Acquire),
            "host.fire blocked the runtime worker and starved the sibling task"
        );
    }

    #[tokio::test]
    async fn a_panicking_fire_loses_only_that_event() {
        let host = Arc::new(FirstFirePanics::default());
        let queue = EventQueue::start(host.clone(), &Handle::current());
        let fork = ForkId {
            session: "session".to_string(),
            bugname: "bug".to_string(),
        };
        queue.fire(fork.clone(), Event::Connect).await;
        queue.fire(fork, Event::KillAudio).await;
        for _ in 0..100 {
            if host.fired.lock().unwrap().len() == 2 {
                break;
            }
            time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            *host.fired.lock().unwrap(),
            vec![None, Some(Event::KillAudio)]
        );
    }

    /// Records every event it is asked to fire as `None` when it panicked on it.
    #[derive(Debug, Default)]
    struct FirstFirePanics {
        fired: Mutex<Vec<Option<Event>>>,
    }

    impl Host for FirstFirePanics {
        fn fire(&self, _fork: &ForkId, event: Event) {
            let mut fired = self.fired.lock().unwrap();
            if fired.is_empty() {
                fired.push(None);
                drop(fired);
                panic!("injected in fire");
            }
            fired.push(Some(event));
        }

        fn break_playback(&self, _session: &str) {
            unreachable!()
        }

        fn end(&self, _fork: &ForkId) {
            unreachable!()
        }
    }

    #[derive(Debug)]
    struct BlockingFire {
        rx: Mutex<Option<std_mpsc::Receiver<()>>>,
        unblocked: AtomicBool,
    }

    impl Host for BlockingFire {
        fn fire(&self, _fork: &ForkId, _event: Event) {
            if let Some(rx) = self.rx.lock().unwrap().take()
                && rx.recv_timeout(Duration::from_millis(200)).is_ok()
            {
                self.unblocked.store(true, Ordering::Release);
            }
        }

        fn break_playback(&self, _session: &str) {
            unreachable!()
        }

        fn end(&self, _fork: &ForkId) {
            unreachable!()
        }
    }
}
