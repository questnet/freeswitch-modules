//! Scenario runner and FreeSWITCH lifecycle entry points for `fs_tests` binaries.

use std::env;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;

use futures_util::FutureExt;

use crate::freeswitch::{FreeSwitch, Variant};

/// Async scenario function executed against a shared [`FreeSwitch`] instance.
pub type Scenario = for<'a> fn(&'a FreeSwitch) -> Pin<Box<dyn Future<Output = ()> + 'a>>;

/// Whether a scenario requires the `test-hooks` module build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Needs {
    Any,
    Hooks,
}

/// Runs scenarios whose name contains the first CLI argument (all when omitted) against one
/// FreeSWITCH process, exiting non-zero if any scenario fails or FreeSWITCH does not stop cleanly.
pub fn run(scenarios: &[(&str, Needs, Scenario)]) {
    let filter = env::args().nth(1).filter(|a| !a.starts_with('-'));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let failed = runtime.block_on(async {
        let variant = Variant::from_env();
        let fs = FreeSwitch::start(variant).await;
        let mut failed = Vec::new();
        for (name, needs, scenario) in scenarios {
            if filter.as_deref().is_some_and(|f| !name.contains(f))
                || (*needs == Needs::Hooks) != (variant == Variant::RustHooks)
            {
                continue;
            }
            println!("scenario {name} ({variant:?}) ...");
            match AssertUnwindSafe(scenario(&fs)).catch_unwind().await {
                Ok(()) => println!("scenario {name} ok"),
                Err(_) => {
                    println!("scenario {name} FAILED");
                    failed.push(*name);
                }
            }
        }
        fs.stop().await;
        failed
    });
    if !failed.is_empty() {
        eprintln!("failed scenarios: {}", failed.join(", "));
        std::process::exit(1);
    }
}

/// Starts FreeSWITCH, runs `f`, and stops it, failing if FreeSWITCH crashes or logs an unexpected
/// CRIT line.
pub fn with_freeswitch<T>(
    f: impl for<'a> FnOnce(&'a FreeSwitch) -> Pin<Box<dyn Future<Output = T> + 'a>>,
) -> T {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let fs = FreeSwitch::start(Variant::from_env()).await;
        let result = f(&fs).await;
        fs.stop().await;
        result
    })
}
