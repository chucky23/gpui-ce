use crate::{PlatformDispatcher, Priority, RunnableVariant, profiler::ThreadTaskTimings};
use parking_lot::{Condvar, Mutex};
use serde::Serialize;
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

static GLOBAL_PAUSE_DEPTH: AtomicUsize = AtomicUsize::new(0);

/// Configuration for the opt-in main-thread heartbeat [`HangWatchdog`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HangWatchdogConfig {
    /// Minimum main-thread stall duration before recording a [`HangEvent`].
    pub threshold: Duration,
    /// Interval at which the watchdog probes the main thread.
    pub poll_interval: Duration,
    /// Maximum number of recent hang records kept in memory.
    pub max_recorded_hangs: usize,
}

impl Default for HangWatchdogConfig {
    fn default() -> Self {
        Self {
            threshold: Duration::from_millis(250),
            poll_interval: Duration::from_millis(50),
            max_recorded_hangs: 64,
        }
    }
}

/// One detected stall of the main UI thread.
#[derive(Clone, Debug, Serialize)]
pub struct HangEvent {
    /// Observed stall duration.
    pub duration: Duration,
    /// Wall-clock timestamp (milliseconds since Unix epoch) when the stall started.
    pub started_at_unix_ms: u64,
    /// `true` if the stall was still in progress when reported, `false` once recovered.
    pub ongoing: bool,
    /// Unfinished task locations captured from [`crate::profiler`] when profiling is enabled.
    pub active_tasks: Vec<String>,
}

/// RAII guard that temporarily suppresses [`HangWatchdog`] alarms while a legitimate
/// synchronous blocking operation (such as a native modal panel or offscreen Metal readback)
/// runs on the main thread.
pub struct HangWatchdogGuard {
    _private: (),
}

impl Drop for HangWatchdogGuard {
    fn drop(&mut self) {
        GLOBAL_PAUSE_DEPTH.fetch_sub(1, Ordering::AcqRel);
    }
}

struct SharedState {
    stop_requested: AtomicBool,
    heartbeat_seq: AtomicU64,
    hangs: Mutex<VecDeque<HangEvent>>,
    wake_lock: Mutex<bool>,
    wake_condvar: Condvar,
}

/// Opt-in background watchdog that monitors main-thread responsiveness via heartbeat pings.
pub struct HangWatchdog {
    shared: Arc<SharedState>,
    thread: Option<JoinHandle<()>>,
}

impl HangWatchdog {
    /// Pauses hang reporting until the returned [`HangWatchdogGuard`] is dropped.
    pub fn pause_guard() -> HangWatchdogGuard {
        GLOBAL_PAUSE_DEPTH.fetch_add(1, Ordering::AcqRel);
        HangWatchdogGuard { _private: () }
    }

    /// Starts a new watchdog probing `dispatcher`'s main thread.
    pub fn start(
        dispatcher: Arc<dyn PlatformDispatcher>,
        config: HangWatchdogConfig,
        on_hang: Option<Arc<dyn Fn(&HangEvent) + Send + Sync>>,
    ) -> Self {
        let shared = Arc::new(SharedState {
            stop_requested: AtomicBool::new(false),
            heartbeat_seq: AtomicU64::new(0),
            hangs: Mutex::new(VecDeque::with_capacity(config.max_recorded_hangs.min(64))),
            wake_lock: Mutex::new(false),
            wake_condvar: Condvar::new(),
        });

        let thread_shared = shared.clone();
        let poll_interval = config.poll_interval.max(Duration::from_millis(5));
        let threshold = config.threshold.max(poll_interval);
        let max_recorded = config.max_recorded_hangs.max(1);

        let thread = thread::Builder::new()
            .name("gpui-hang-watchdog".to_string())
            .spawn(move || {
                let mut expected_seq: u64 = 0;
                let mut pending_since: Option<(Instant, u64)> = None;
                let mut reported_ongoing = false;

                while !thread_shared.stop_requested.load(Ordering::Acquire) {
                    let suppressed = is_watchdog_suppressed();
                    if suppressed {
                        pending_since = None;
                        reported_ongoing = false;
                    } else if pending_since.is_none() {
                        expected_seq = expected_seq.wrapping_add(1);
                        let target_seq = expected_seq;
                        let ping_shared = thread_shared.clone();
                        let started_unix_ms = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|duration| duration.as_millis() as u64)
                            .unwrap_or(0);
                        pending_since = Some((Instant::now(), started_unix_ms));
                        reported_ongoing = false;
                        dispatcher.dispatch_on_main_thread(
                            RunnableVariant::Compat(runnable_from_fn(move || {
                                ping_shared
                                    .heartbeat_seq
                                    .store(target_seq, Ordering::Release);
                            })),
                            Priority::High,
                        );
                    }

                    {
                        let mut stopped = thread_shared.wake_lock.lock();
                        if !*stopped {
                            let _ = thread_shared
                                .wake_condvar
                                .wait_for(&mut stopped, poll_interval);
                        }
                    }

                    if thread_shared.stop_requested.load(Ordering::Acquire) {
                        break;
                    }

                    if is_watchdog_suppressed() {
                        pending_since = None;
                        reported_ongoing = false;
                        continue;
                    }

                    if let Some((started_at, started_unix_ms)) = pending_since {
                        let ack_seq = thread_shared.heartbeat_seq.load(Ordering::Acquire);
                        if ack_seq == expected_seq {
                            let elapsed = started_at.elapsed();
                            if reported_ongoing || elapsed >= threshold {
                                record_hang(
                                    &thread_shared,
                                    max_recorded,
                                    &on_hang,
                                    HangEvent {
                                        duration: elapsed,
                                        started_at_unix_ms: started_unix_ms,
                                        ongoing: false,
                                        active_tasks: snapshot_active_tasks(),
                                    },
                                );
                            }
                            pending_since = None;
                            reported_ongoing = false;
                        } else if !reported_ongoing && started_at.elapsed() >= threshold {
                            reported_ongoing = true;
                            record_hang(
                                &thread_shared,
                                max_recorded,
                                &on_hang,
                                HangEvent {
                                    duration: started_at.elapsed(),
                                    started_at_unix_ms: started_unix_ms,
                                    ongoing: true,
                                    active_tasks: snapshot_active_tasks(),
                                },
                            );
                        }
                    }
                }
            })
            .ok();

        Self { shared, thread }
    }

    /// Returns a snapshot of recently recorded main-thread hangs.
    pub fn recent_hangs(&self) -> Vec<HangEvent> {
        self.shared.hangs.lock().iter().cloned().collect()
    }

    /// Clears the recorded hang history.
    pub fn clear_hangs(&self) {
        self.shared.hangs.lock().clear();
    }
}

impl Drop for HangWatchdog {
    fn drop(&mut self) {
        self.shared.stop_requested.store(true, Ordering::Release);
        {
            let mut stopped = self.shared.wake_lock.lock();
            *stopped = true;
            self.shared.wake_condvar.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn is_watchdog_suppressed() -> bool {
    if GLOBAL_PAUSE_DEPTH.load(Ordering::Acquire) > 0 {
        return true;
    }
    #[cfg(feature = "frame-trace")]
    if crate::frame_trace::is_active() {
        return true;
    }
    false
}

fn runnable_from_fn(f: impl FnOnce() + Send + 'static) -> async_task::Runnable {
    let (runnable, task) = async_task::spawn(async move { f() }, |_| {});
    task.detach();
    runnable
}

fn snapshot_active_tasks() -> Vec<String> {
    if !crate::profiler::is_profiler_enabled() {
        return Vec::new();
    }
    ThreadTaskTimings::collect_all()
        .into_iter()
        .flat_map(|thread_timings| {
            let thread_label = thread_timings
                .thread_name
                .unwrap_or_else(|| format!("{:?}", thread_timings.thread_id));
            thread_timings
                .timings
                .into_iter()
                .filter(|timing| timing.end.is_none())
                .map(move |timing| {
                    format!(
                        "{thread_label}: {}:{}:{}",
                        timing.location.file(),
                        timing.location.line(),
                        timing.location.column()
                    )
                })
        })
        .collect()
}

fn record_hang(
    shared: &SharedState,
    max_recorded: usize,
    on_hang: &Option<Arc<dyn Fn(&HangEvent) + Send + Sync>>,
    event: HangEvent,
) {
    log::warn!(
        "gpui main-thread hang detected ({} ms, ongoing={})",
        event.duration.as_millis(),
        event.ongoing
    );
    {
        let mut hangs = shared.hangs.lock();
        if hangs.len() >= max_recorded {
            hangs.pop_front();
        }
        hangs.push_back(event.clone());
    }
    if let Some(callback) = on_hang {
        callback(&event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RealtimePriority, TaskTiming};
    use std::sync::atomic::AtomicBool;

    struct StallableDispatcher {
        stalled: Arc<AtomicBool>,
    }

    impl PlatformDispatcher for StallableDispatcher {
        fn get_all_timings(&self) -> Vec<ThreadTaskTimings> {
            Vec::new()
        }

        fn get_current_thread_timings(&self) -> Vec<TaskTiming> {
            Vec::new()
        }

        fn is_main_thread(&self) -> bool {
            false
        }

        fn dispatch(
            &self,
            _runnable: RunnableVariant,
            _label: Option<crate::TaskLabel>,
            _priority: Priority,
        ) {
        }

        fn dispatch_on_main_thread(&self, runnable: RunnableVariant, _priority: Priority) {
            if !self.stalled.load(Ordering::Acquire) {
                match runnable {
                    RunnableVariant::Meta(runnable) => {
                        runnable.run();
                    }
                    RunnableVariant::Compat(runnable) => {
                        runnable.run();
                    }
                }
            }
        }

        fn dispatch_after(&self, _duration: Duration, _runnable: RunnableVariant) {}

        fn spawn_realtime(&self, _priority: RealtimePriority, _f: Box<dyn FnOnce() + Send>) {}
    }

    #[test]
    fn watchdog_detects_stall_and_respects_pause_guard() {
        let stalled = Arc::new(AtomicBool::new(true));
        let dispatcher = Arc::new(StallableDispatcher {
            stalled: stalled.clone(),
        });
        let seen = Arc::new(AtomicUsize::new(0));
        let seen_cb = seen.clone();

        let watchdog = HangWatchdog::start(
            dispatcher.clone(),
            HangWatchdogConfig {
                threshold: Duration::from_millis(25),
                poll_interval: Duration::from_millis(10),
                max_recorded_hangs: 8,
            },
            Some(Arc::new(move |_| {
                seen_cb.fetch_add(1, Ordering::Relaxed);
            })),
        );

        thread::sleep(Duration::from_millis(70));
        assert!(seen.load(Ordering::Relaxed) >= 1);
        assert!(!watchdog.recent_hangs().is_empty());

        // С паузой новые подвисания не регистрируются.
        let _guard = HangWatchdog::pause_guard();
        watchdog.clear_hangs();
        thread::sleep(Duration::from_millis(60));
        assert!(watchdog.recent_hangs().is_empty());
    }
}
