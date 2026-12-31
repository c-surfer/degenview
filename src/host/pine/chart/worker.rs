//! One applied script's background runner: a persistent `ExecutionController` fed the chart's
//! bars on the work queue, latest request first.

use super::super::{KlineSecurityDataProvider, SeriesHold};
use crate::host::main_window_notify;
use crate::service::notify::Notify;
use crate::store::scripts::registry::LibraryRegistry;
use degenview_market_core::{Kline, Timeframe};
use degenview_pine::compiler::program::{ChartTheme, InputValue, SymbolInfo, VisualOutput};
use degenview_pine::logs::LogBatch;
use degenview_pine::runtime::execution::ExecutionController;
use degenview_pine::syntax::token::{Diagnostic, Limits};
use eframe::egui;
use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, Sender},
};

/// What the chart's bars are for one request: a complete snapshot (a full change, a new run, or
/// a visible-range change) or just the newest bar (a forming-bar tick in the same full epoch).
pub(super) enum WorkerBars {
    Full {
        /// The complete bars of the full epoch, shared across runs and frames.
        bars: Arc<Vec<Kline>>,
        /// The newest bar after later tails, when this full snapshot's last value is behind.
        tail: Option<Kline>,
        revision: u64,
        full_revision: u64,
    },
    Tail {
        last: Kline,
        revision: u64,
        full_revision: u64,
    },
}

pub(super) struct WorkerRequest {
    pub(super) generation: u64,
    pub(super) bars: WorkerBars,
    pub(super) visible_range: Option<(i64, i64)>,
    pub(super) now_ms: i64,
}

pub(super) struct WorkerResult {
    pub(super) generation: u64,
    pub(super) output: Arc<VisualOutput>,
    /// Whether the output is new; when false the run keeps the one it showed and its styling.
    pub(super) changed: bool,
    pub(super) error: Option<Diagnostic>,
    pub(super) logs: LogBatch,
    /// The controller compiled the declaration, so `output.overlay` is authoritative even when
    /// execution stopped with a runtime error.
    pub(super) placement_known: bool,
    /// A tail arrived without the full snapshot it belongs to: the host asks for a full request
    /// instead of keeping an output that was never computed over these bars.
    pub(super) reload: bool,
    /// The library catalog revision the worker compiled with.
    pub(super) libraries: u64,
}

/// What the controller is built from, on the first request.
pub(super) struct WorkerConfig {
    pub(super) theme: ChartTheme,
    pub(super) source: String,
    pub(super) inputs: HashMap<String, InputValue>,
    pub(super) symbol: SymbolInfo,
    /// The length of the chart's bars, when their times cannot say (price-based charts).
    pub(super) bar_seconds: Option<f64>,
    /// The timeframe the chart is set to.
    pub(super) timeframe: Option<Timeframe>,
    /// Keeps the `request.*` series the run reads.
    pub(super) series: SeriesHold,
    /// The library catalog revision this worker was started for.
    pub(super) libraries: u64,
}

enum WorkerEngine {
    Uninitialized(Box<WorkerConfig>),
    Ready(Box<ExecutionController>),
    Failed(Diagnostic),
}

struct WorkerState {
    engine: Option<WorkerEngine>,
    pending: Option<WorkerRequest>,
    /// The last complete bars snapshot requested, to rebuild a tail if one ever arrives before
    /// its full epoch has reached the controller.
    latest_full: Option<(Arc<Vec<Kline>>, u64)>,
    /// The library catalog revision the engine's program was compiled against.
    libraries: u64,
    running: bool,
    cancelled: bool,
    /// How many updates a ready controller has run and how many replayed the whole history.
    #[cfg(test)]
    updates: u64,
    #[cfg(test)]
    rebuilds: u64,
}

/// Latest-wins background runner. Only one work-queue job touches a controller at a time; updates
/// arriving while it runs replace the pending snapshot rather than building an unbounded queue.
pub(super) struct PineWorker {
    state: Arc<Mutex<WorkerState>>,
    pub(super) results: Receiver<WorkerResult>,
    result_sender: Sender<WorkerResult>,
    repaint: Notify,
    cancellation: Arc<AtomicBool>,
}

/// Merges `new` over an earlier pending request: a full snapshot stays the base and takes the
/// newer tail; a newer full replaces it; tails of one epoch replace one another. The newest
/// request's generation, visible range and clock win.
fn merge_requests(old: WorkerRequest, new: WorkerRequest) -> WorkerRequest {
    let WorkerRequest {
        generation,
        bars: new_bars,
        visible_range,
        now_ms,
    } = new;
    let bars = match (old.bars, new_bars) {
        (
            WorkerBars::Full {
                bars,
                full_revision: old_full,
                ..
            },
            WorkerBars::Tail {
                last,
                revision,
                full_revision,
            },
        ) if old_full == full_revision => WorkerBars::Full {
            bars,
            tail: Some(last),
            revision,
            full_revision,
        },
        (_, bars) => bars,
    };
    WorkerRequest {
        generation,
        bars,
        visible_range,
        now_ms,
    }
}

/// Complete `bars` with a later `tail`, when one came after the snapshot.
fn bars_with_tail(bars: &[Kline], tail: Option<&Kline>) -> Option<Vec<Kline>> {
    let last = tail?;
    if bars.last() == Some(last) {
        return None;
    }
    let mut current = bars.to_vec();
    match current.last_mut() {
        Some(slot) => *slot = last.clone(),
        None => current.push(last.clone()),
    }
    Some(current)
}

impl PineWorker {
    pub(super) fn new(config: WorkerConfig, repaint: egui::Context) -> Self {
        let (result_sender, results) = mpsc::channel();
        let libraries = config.libraries;
        Self {
            state: Arc::new(Mutex::new(WorkerState {
                engine: Some(WorkerEngine::Uninitialized(Box::new(config))),
                pending: None,
                latest_full: None,
                libraries,
                running: false,
                cancelled: false,
                #[cfg(test)]
                updates: 0,
                #[cfg(test)]
                rebuilds: 0,
            })),
            results,
            result_sender,
            repaint: main_window_notify(&repaint),
            cancellation: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(super) fn request(&self, request: WorkerRequest) {
        crate::perf::count("worker_requests", 1);
        let should_start = {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            if state.cancelled {
                return;
            }
            let request = match state.pending.take() {
                Some(pending) => {
                    crate::perf::count("worker_pending_replaced", 1);
                    merge_requests(pending, request)
                }
                None => request,
            };
            if let WorkerBars::Full {
                bars,
                full_revision,
                ..
            } = &request.bars
            {
                state.latest_full = Some((Arc::clone(bars), *full_revision));
            }
            state.pending = Some(request);
            if state.running {
                false
            } else {
                state.running = true;
                true
            }
        };
        if !should_start {
            return;
        }
        let state = Arc::clone(&self.state);
        let sender = self.result_sender.clone();
        let repaint = self.repaint.clone();
        let cancellation = Arc::clone(&self.cancellation);
        crate::service::work_queue::SCRIPTS.submit(move || {
            loop {
                let (request, engine, latest_full, libraries) = {
                    let Ok(mut state) = state.lock() else {
                        return;
                    };
                    if state.cancelled {
                        state.running = false;
                        return;
                    }
                    let Some(request) = state.pending.take() else {
                        state.running = false;
                        return;
                    };
                    let engine = state.engine.take().expect("worker engine");
                    let latest_full = state.latest_full.clone();
                    let libraries = state.libraries;
                    (request, engine, latest_full, libraries)
                };
                let (mut engine, libraries) = match engine {
                    WorkerEngine::Uninitialized(config) => {
                        let WorkerConfig {
                            theme,
                            source,
                            inputs,
                            symbol,
                            bar_seconds,
                            timeframe,
                            series,
                            libraries: _,
                        } = *config;
                        let libraries = LibraryRegistry::revision();
                        let compiled = crate::perf::timing("worker_compile.ns", || {
                            ExecutionController::new(
                                &source,
                                inputs,
                                symbol,
                                request.visible_range,
                                Limits::default(),
                                &LibraryRegistry,
                                Some(Box::new(KlineSecurityDataProvider::holding(series.clone()))),
                                Some(Arc::clone(&cancellation)),
                            )
                        });
                        let compiled = match compiled {
                            Ok(controller) => {
                                let controller = controller.with_theme(theme).with_logs();
                                let controller = match timeframe {
                                    Some(timeframe) => controller.with_timeframe(timeframe),
                                    None => controller,
                                };
                                WorkerEngine::Ready(Box::new(match bar_seconds {
                                    Some(seconds) => controller.with_bar_seconds(seconds),
                                    None => controller,
                                }))
                            }
                            Err(error) => {
                                // A script that does not compile reads nothing.
                                series.settle();
                                WorkerEngine::Failed(error)
                            }
                        };
                        (compiled, libraries)
                    }
                    engine => (engine, libraries),
                };
                let WorkerRequest {
                    generation,
                    bars,
                    visible_range,
                    now_ms,
                } = request;
                let mut reload = false;
                #[cfg(test)]
                let mut rebuilt = false;
                let result = match &mut engine {
                    WorkerEngine::Ready(controller) => {
                        let update = crate::perf::timing("worker_update.ns", || match bars {
                            WorkerBars::Full {
                                bars,
                                tail,
                                revision,
                                full_revision,
                            } => {
                                if let Some(current) = bars_with_tail(&bars, tail.as_ref()) {
                                    controller.update_revised(
                                        &current,
                                        revision,
                                        full_revision,
                                        visible_range,
                                        now_ms,
                                    )
                                } else {
                                    controller.update_revised(
                                        &bars,
                                        revision,
                                        full_revision,
                                        visible_range,
                                        now_ms,
                                    )
                                }
                            }
                            WorkerBars::Tail {
                                last,
                                revision,
                                full_revision,
                            } => {
                                if controller.can_apply_tail(full_revision) {
                                    controller.update_tail(
                                        last,
                                        revision,
                                        full_revision,
                                        visible_range,
                                        now_ms,
                                    )
                                } else if let Some((bars, full)) = latest_full
                                    && full == full_revision
                                {
                                    let current = bars_with_tail(&bars, Some(&last))
                                        .unwrap_or_else(|| bars.as_ref().clone());
                                    controller.update_revised(
                                        &current,
                                        revision,
                                        full_revision,
                                        visible_range,
                                        now_ms,
                                    )
                                } else {
                                    // No full snapshot for this tail reached this controller: ask
                                    // the host for one rather than reporting unchanged output.
                                    reload = true;
                                    controller.unchanged_update()
                                }
                            }
                        });
                        #[cfg(test)]
                        {
                            rebuilt = update.rebuilt;
                            if update.rebuilt {
                                crate::perf::count("worker_rebuilds", 1);
                            }
                        }
                        WorkerResult {
                            generation,
                            output: update.output,
                            changed: update.changed,
                            error: update.error,
                            logs: update.logs,
                            placement_known: true,
                            reload,
                            libraries,
                        }
                    }
                    WorkerEngine::Failed(error) => WorkerResult {
                        generation,
                        output: Arc::new(VisualOutput::default()),
                        changed: true,
                        error: Some(error.clone()),
                        logs: LogBatch::default(),
                        placement_known: false,
                        reload: false,
                        libraries,
                    },
                    WorkerEngine::Uninitialized(_) => unreachable!(),
                };
                {
                    let Ok(mut state) = state.lock() else {
                        return;
                    };
                    state.engine = Some(engine);
                    state.libraries = libraries;
                    #[cfg(test)]
                    if matches!(state.engine.as_ref(), Some(WorkerEngine::Ready(_))) {
                        state.updates += 1;
                        state.rebuilds += u64::from(rebuilt);
                    }
                    if state.cancelled {
                        state.running = false;
                        return;
                    }
                }
                crate::perf::count("worker_results", 1);
                let _ = sender.send(result);
                repaint.notify();
            }
        });
    }
}

#[cfg(test)]
impl PineWorker {
    /// `(updates a ready controller ran, whole-history rebuilds it did)`.
    pub(super) fn counts_for_tests(&self) -> (u64, u64) {
        match self.state.lock() {
            Ok(state) => (state.updates, state.rebuilds),
            Err(_) => (0, 0),
        }
    }
}

impl Drop for PineWorker {
    fn drop(&mut self) {
        self.cancellation.store(true, Ordering::Release);
        if let Ok(mut state) = self.state.lock() {
            state.cancelled = true;
            state.pending = None;
        }
    }
}
