//! Opt-in frame instrumentation for the performance baseline.
//!
//! While `DEGENVIEW_PERF` is on (or a test calls [`enable_for_tests`]), counters and their sums
//! live in a process-global map shared by every thread: recording takes a lock and may allocate.
//! With the flag off every counter or timing call is a single relaxed atomic check (the first one
//! reads `DEGENVIEW_PERF` from the environment) and does no locking or allocation. An empty value,
//! `0`, `off` or `false` (ignoring case) mean off; any other trimmed value means on.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Instant;

const UNKNOWN: u8 = 0;
const OFF: u8 = 1;
const ON: u8 = 2;

static STATE: AtomicU8 = AtomicU8::new(UNKNOWN);
static COUNTS: Mutex<BTreeMap<&'static str, u64>> = Mutex::new(BTreeMap::new());

/// Whether measurements are collected in this process. The first check reads `DEGENVIEW_PERF`
/// and keeps the answer.
pub(crate) fn enabled() -> bool {
    match STATE.load(Ordering::Relaxed) {
        ON => true,
        OFF => false,
        _ => {
            let on = std::env::var("DEGENVIEW_PERF").ok().is_some_and(|value| {
                let value = value.trim();
                !value.is_empty()
                    && value != "0"
                    && !value.eq_ignore_ascii_case("off")
                    && !value.eq_ignore_ascii_case("false")
            });
            STATE.store(if on { ON } else { OFF }, Ordering::Relaxed);
            on
        }
    }
}

/// Turns measurements on for ignored tests, whatever the environment says.
#[allow(dead_code)]
pub(crate) fn enable_for_tests() {
    STATE.store(ON, Ordering::Relaxed);
}

fn add(name: &'static str, amount: u64) {
    let mut counts = COUNTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *counts.entry(name).or_insert(0) += amount;
}

/// Adds `amount` to the counter `name`; the key is recorded even when `amount` is zero.
pub(crate) fn count(name: &'static str, amount: u64) {
    if !enabled() {
        return;
    }
    add(name, amount);
}

/// Runs `f`, adding its elapsed nanoseconds under `name`.
pub(crate) fn timing<R>(name: &'static str, f: impl FnOnce() -> R) -> R {
    if !enabled() {
        return f();
    }
    let started = Instant::now();
    let result = f();
    add(name, started.elapsed().as_nanos() as u64);
    result
}

/// Every thread's counters, sorted by name.
pub(crate) fn snapshot() -> Vec<(&'static str, u64)> {
    let counts = COUNTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    counts.iter().map(|(name, value)| (*name, *value)).collect()
}

/// Clears every thread's counters.
pub(crate) fn reset() {
    let mut counts = COUNTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    counts.clear();
}
