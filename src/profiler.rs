use std::{
    cell::LazyCell,
    collections::VecDeque,
    hash::{DefaultHasher, Hash, Hasher},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::ThreadId,
    time::Instant,
};

use serde::{Deserialize, Serialize};

static PROFILER_ENABLED: AtomicBool = AtomicBool::new(false);

/// Enables or disables recording of per-thread task timings in the profiler.
pub fn set_profiler_enabled(enabled: bool) {
    PROFILER_ENABLED.store(enabled, Ordering::Relaxed);
}

/// Returns whether per-thread task timing collection is currently enabled.
pub fn is_profiler_enabled() -> bool {
    PROFILER_ENABLED.load(Ordering::Relaxed)
}

#[doc(hidden)]
#[derive(Debug, Copy, Clone)]
pub struct TaskTiming {
    pub location: &'static core::panic::Location<'static>,
    pub start: Instant,
    pub end: Option<Instant>,
}

#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct ThreadTaskTimings {
    pub thread_name: Option<String>,
    pub thread_id: ThreadId,
    pub timings: Vec<TaskTiming>,
}

impl ThreadTaskTimings {
    pub(crate) fn collect_all() -> Vec<Self> {
        // Сначала поднимаем `Arc` под коротким локом и отпускаем `GLOBAL_THREAD_TIMINGS`:
        // если рабочий поток завершился, падение последнего `Arc` вызовет `ThreadTimings::drop`,
        // который сам берёт `GLOBAL_THREAD_TIMINGS` (иначе возникает deadlock).
        let upgraded: Vec<(ThreadId, Arc<GuardedTaskTimings>)> = {
            let global_timings = GLOBAL_THREAD_TIMINGS.lock();
            global_timings
                .iter()
                .filter_map(|entry| {
                    entry
                        .timings
                        .upgrade()
                        .map(|timings| (entry.thread_id, timings))
                })
                .collect()
        };

        upgraded
            .into_iter()
            .map(|(thread_id, timings)| {
                let timings = timings.lock();
                let thread_name = timings.thread_name.clone();
                let queue = &timings.timings;

                let mut vec = Vec::with_capacity(queue.len());
                let (s1, s2) = queue.as_slices();
                vec.extend_from_slice(s1);
                vec.extend_from_slice(s2);

                ThreadTaskTimings {
                    thread_name,
                    thread_id,
                    timings: vec,
                }
            })
            .collect()
    }
}

/// Serializable variant of [`core::panic::Location`]
#[derive(Debug, Copy, Clone, Serialize, Deserialize)]
pub struct SerializedLocation<'a> {
    /// Name of the source file
    pub file: &'a str,
    /// Line in the source file
    pub line: u32,
    /// Column in the source file
    pub column: u32,
}

impl<'a> From<&'a core::panic::Location<'a>> for SerializedLocation<'a> {
    fn from(value: &'a core::panic::Location<'a>) -> Self {
        SerializedLocation {
            file: value.file(),
            line: value.line(),
            column: value.column(),
        }
    }
}

/// Serializable variant of [`TaskTiming`]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SerializedTaskTiming<'a> {
    /// Location of the timing
    #[serde(borrow)]
    pub location: SerializedLocation<'a>,
    /// Time at which the measurement was reported in nanoseconds
    pub start: u128,
    /// Duration of the measurement in nanoseconds
    pub duration: u128,
}

impl<'a> SerializedTaskTiming<'a> {
    /// Convert an array of [`TaskTiming`] into their serializable format
    ///
    /// # Params
    ///
    /// `anchor` - [`Instant`] that should be earlier than all timings to use as base anchor
    pub fn convert(anchor: Instant, timings: &[TaskTiming]) -> Vec<SerializedTaskTiming<'static>> {
        let serialized = timings
            .iter()
            .map(|timing| {
                let start = timing.start.duration_since(anchor).as_nanos();
                let duration = timing
                    .end
                    .unwrap_or_else(|| Instant::now())
                    .duration_since(timing.start)
                    .as_nanos();
                SerializedTaskTiming {
                    location: timing.location.into(),
                    start,
                    duration,
                }
            })
            .collect::<Vec<_>>();

        serialized
    }
}

/// Serializable variant of [`ThreadTaskTimings`]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SerializedThreadTaskTimings<'a> {
    /// Thread name
    pub thread_name: Option<String>,
    /// Hash of the thread id
    pub thread_id: u64,
    /// Timing records for this thread
    #[serde(borrow)]
    pub timings: Vec<SerializedTaskTiming<'a>>,
}

impl<'a> SerializedThreadTaskTimings<'a> {
    /// Convert [`ThreadTaskTimings`] into their serializable format
    ///
    /// # Params
    ///
    /// `anchor` - [`Instant`] that should be earlier than all timings to use as base anchor
    pub fn convert(
        anchor: Instant,
        timings: ThreadTaskTimings,
    ) -> SerializedThreadTaskTimings<'static> {
        let serialized_timings = SerializedTaskTiming::convert(anchor, &timings.timings);

        let mut hasher = DefaultHasher::new();
        timings.thread_id.hash(&mut hasher);
        let thread_id = hasher.finish();

        SerializedThreadTaskTimings {
            thread_name: timings.thread_name,
            thread_id,
            timings: serialized_timings,
        }
    }
}

// Allow up to 20mb of task timing entries per thread when profiler is enabled.
const MAX_TASK_TIMINGS: usize = (20 * 1024 * 1024) / core::mem::size_of::<TaskTiming>();

pub(crate) type TaskTimings = VecDeque<TaskTiming>;
pub(crate) type GuardedTaskTimings = spin::Mutex<ThreadTimings>;

pub(crate) struct GlobalThreadTimings {
    pub thread_id: ThreadId,
    pub timings: std::sync::Weak<GuardedTaskTimings>,
}

pub(crate) static GLOBAL_THREAD_TIMINGS: spin::Mutex<Vec<GlobalThreadTimings>> =
    spin::Mutex::new(Vec::new());

thread_local! {
    pub(crate) static THREAD_TIMINGS: LazyCell<Arc<GuardedTaskTimings>> = LazyCell::new(|| {
        let current_thread = std::thread::current();
        let thread_name = current_thread.name();
        let thread_id = current_thread.id();
        let timings = ThreadTimings::new(thread_name.map(|e| e.to_string()), thread_id);
        let timings = Arc::new(spin::Mutex::new(timings));

        {
            let timings = Arc::downgrade(&timings);
            let global_timings = GlobalThreadTimings {
                thread_id: std::thread::current().id(),
                timings,
            };
            GLOBAL_THREAD_TIMINGS.lock().push(global_timings);
        }

        timings
    });
}

pub(crate) struct ThreadTimings {
    pub thread_name: Option<String>,
    pub thread_id: ThreadId,
    pub timings: TaskTimings,
}

impl ThreadTimings {
    pub(crate) fn new(thread_name: Option<String>, thread_id: ThreadId) -> Self {
        ThreadTimings {
            thread_name,
            thread_id,
            timings: VecDeque::new(),
        }
    }
}

impl Drop for ThreadTimings {
    fn drop(&mut self) {
        let mut thread_timings = GLOBAL_THREAD_TIMINGS.lock();

        let Some((index, _)) = thread_timings
            .iter()
            .enumerate()
            .find(|(_, t)| t.thread_id == self.thread_id)
        else {
            return;
        };
        thread_timings.swap_remove(index);
    }
}

pub(crate) fn get_all_timings() -> Vec<ThreadTaskTimings> {
    if !is_profiler_enabled() {
        return Vec::new();
    }
    ThreadTaskTimings::collect_all()
}

pub(crate) fn get_current_thread_timings() -> Vec<TaskTiming> {
    if !is_profiler_enabled() {
        return Vec::new();
    }
    THREAD_TIMINGS.with(|timings| {
        let timings = timings.lock();
        let queue = &timings.timings;
        let mut vec = Vec::with_capacity(queue.len());
        let (s1, s2) = queue.as_slices();
        vec.extend_from_slice(s1);
        vec.extend_from_slice(s2);
        vec
    })
}

pub(crate) fn add_task_timing(timing: TaskTiming) {
    if !is_profiler_enabled() {
        return;
    }
    THREAD_TIMINGS.with(|timings| {
        let mut timings = timings.lock();
        let timings = &mut timings.timings;

        if let Some(last_timing) = timings.back_mut() {
            if last_timing.location == timing.location {
                last_timing.end = timing.end;
                return;
            }
        }

        if timings.len() >= MAX_TASK_TIMINGS {
            timings.pop_front();
        }
        timings.push_back(timing);
    });
}

pub(crate) fn finish_task_timing(end: Instant) {
    if !is_profiler_enabled() {
        return;
    }
    THREAD_TIMINGS.with(|timings| {
        let mut timings = timings.lock();
        if let Some(last_timing) = timings.timings.back_mut() {
            last_timing.end = Some(end);
        }
    });
}
