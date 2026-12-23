//! Lightweight, opt-in performance counters for the Pine engine. Off by default: while off every
//! counter or timing call is one relaxed atomic check (the first one reads `DEGENVIEW_PERF` from
//! the environment) and reads no clock or allocates. Empty, `0`, `off` and `false` (ignoring
//! case) mean off; any other trimmed value means on, and the counters are then process-global
//! atomics. Pure std: its only environment access is reading `DEGENVIEW_PERF`, and it never
//! prints or touches files.

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::time::Instant;

#[derive(Clone, Copy, Debug)]
#[repr(usize)]
pub enum PineCounter {
    ExecUpdateCalls,
    ExecNoop,
    ExecCompareNs,
    ExecCompareCalls,
    ExecCompareSkipped,
    ExecAgreesNs,
    ExecNoteCopyCalls,
    ExecNoteCopyBars,
    ExecNoteTailCalls,
    ExecRebuildCalls,
    ExecRebuildNs,
    ExecKeepsViewFalse,
    ExecResultCalls,
    ExecOutputNs,
    ExecOutputBars,
    ExecOutputSkipped,
    ExecCompileCalls,
    ExecCompileNs,
    ExecUpdateNs,
    CompileCacheHits,
    CompileCacheMisses,
    CompileCacheEvictions,
}

const COUNTER_COUNT: usize = 22;

const NAMES: [&str; COUNTER_COUNT] = [
    "exec_update_calls",
    "exec_noop",
    "exec_compare_ns",
    "exec_compare_calls",
    "exec_compare_skipped",
    "exec_agrees_ns",
    "exec_note_copy_calls",
    "exec_note_copy_bars",
    "exec_note_tail_calls",
    "exec_rebuild_calls",
    "exec_rebuild_ns",
    "exec_keeps_view_false",
    "exec_result_calls",
    "exec_output_ns",
    "exec_output_bars",
    "exec_output_skipped",
    "exec_compile_calls",
    "exec_compile_ns",
    "exec_update_ns",
    "compile_cache_hits",
    "compile_cache_misses",
    "compile_cache_evictions",
];

const UNKNOWN: u8 = 0;
const OFF: u8 = 1;
const ON: u8 = 2;

static COUNTERS: [AtomicU64; COUNTER_COUNT] = [const { AtomicU64::new(0) }; COUNTER_COUNT];
static STATE: AtomicU8 = AtomicU8::new(UNKNOWN);

/// Whether counters are on: enabled explicitly for tests, or by `DEGENVIEW_PERF`. The first check
/// reads the environment and keeps the answer.
pub fn enabled() -> bool {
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

/// Turns the counters on for the rest of the process (tests and the app's perf build).
pub fn enable_for_tests() {
    STATE.store(ON, Ordering::Relaxed);
}

/// Adds `n` to a counter.
pub fn add(counter: PineCounter, n: u64) {
    if !enabled() {
        return;
    }
    COUNTERS[counter as usize].fetch_add(n, Ordering::Relaxed);
}

/// Times `f` in nanoseconds and adds the elapsed time to `counter`.
pub fn timing<R>(counter: PineCounter, f: impl FnOnce() -> R) -> R {
    if !enabled() {
        return f();
    }
    let start = Instant::now();
    let result = f();
    add(counter, start.elapsed().as_nanos() as u64);
    result
}

/// Every counter's current value, in a fixed order.
pub fn snapshot() -> Vec<(&'static str, u64)> {
    NAMES
        .iter()
        .zip(COUNTERS.iter())
        .map(|(name, value)| (*name, value.load(Ordering::Relaxed)))
        .collect()
}

/// Zeroes every counter.
pub fn reset() {
    for counter in &COUNTERS {
        counter.store(0, Ordering::Relaxed);
    }
}
