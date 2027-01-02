//! Заблаговременное получение drawable во вспомогательном потоке.
//!
//! `CAMetalLayer.nextDrawable()` блокирует вызывающий поток, пока конвейер показа не вернёт
//! свободный буфер. Под нагрузкой WindowServer это до 15 мс, и главный поток пропускает такт
//! DisplayLink и задерживает ввод. Здесь блокируется вспомогательный поток, а главный берёт
//! готовый drawable без ожидания или откладывает показ до сигнала готовности.
//!
//! Логика очереди отделена от Metal: источник drawable и сигнал главному потоку передаются
//! замыканиями, поэтому её можно проверить без окна.

use std::{
    mem,
    sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock},
    thread,
    time::{Duration, Instant},
};

/// Переменная окружения, управляющая заблаговременным получением drawable. По умолчанию
/// включено; значение `0` возвращает прежний путь, чтобы одна сборка мерилась в обоих режимах.
pub(crate) const ASYNC_DRAWABLE_ENV: &str = "GPUI_ASYNC_DRAWABLE";

pub(crate) fn async_drawable_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| parse_async_drawable(std::env::var_os(ASYNC_DRAWABLE_ENV).as_deref()))
}

/// Режим выключает только точное значение `0`: без переменной и при любом другом значении
/// drawable берётся заранее вспомогательным потоком.
fn parse_async_drawable(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_none_or(|value| value != "0")
}

/// Итог неблокирующей попытки взять drawable.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DrawableTake<D> {
    Ready(D),
    /// Вспомогательный поток ещё ждёт буфер. После его получения вызывается сигнал готовности.
    NotReady,
    /// Источник вернул пустой результат, пока показ ждал (у `nextDrawable` истёк тайм-аут или
    /// у слоя нулевой размер). Новое получение запрошено без сигнала готовности: иначе слой без
    /// буферов зациклил бы повторы показа. Как и прежде, показ повторит следующее изменение
    /// сцены.
    Unavailable,
}

struct PrefetchState<D> {
    ready: Option<D>,
    acquire_requested: bool,
    acquiring: bool,
    /// Хотя бы один запрос кадра уже обращался к предвыборке: до первого показа окна смена
    /// размера не должна запускать фоновый `nextDrawable` раньше времени.
    primed: bool,
    /// Номер поколения цели (растёт при смене `drawableSize`): позволяет отбросить буфер
    /// старого размера, если он вернулся из уже выполнявшегося `nextDrawable`.
    generation: u64,
    /// Если цель сменилась во время активного `acquire` и новый режим допускает фоновую
    /// предвыборку, поток сразу повторит получение после отбрасывания устаревшего буфера.
    retry_on_stale: bool,
    /// Источник вернул пустой результат, пока его ждали. Пустой результат фонового получения
    /// не запоминается: к следующему показу он устарел бы.
    last_acquire_failed: bool,
    /// Главный поток отложил показ и ждёт сигнала готовности.
    presentation_waiting: bool,
    /// `take_blocking` ждёт результата на условной переменной.
    blocking_waiting: bool,
    shutdown: bool,
}

impl<D> PrefetchState<D> {
    fn request_acquire(&mut self) {
        if self.ready.is_none() && !self.acquiring {
            self.acquire_requested = true;
        }
    }
}

struct PrefetchShared<D> {
    state: Mutex<PrefetchState<D>>,
    changed: Condvar,
}

impl<D> PrefetchShared<D> {
    fn lock(&self) -> MutexGuard<'_, PrefetchState<D>> {
        // Состояние меняется короткими участками без паники внутри, поэтому отравленный
        // мьютекс не оставляет его несогласованным.
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Держит не больше одного заранее взятого drawable. Источник вызывается только из одного
/// вспомогательного потока, поэтому `nextDrawable` слоя никогда не выполняется параллельно.
pub(crate) struct DrawablePrefetcher<D: Send + 'static> {
    shared: Arc<PrefetchShared<D>>,
}

impl<D: Send + 'static> DrawablePrefetcher<D> {
    /// Запускает вспомогательный поток без дополнительной проверки актуальности в воркере
    /// (удобно для модульных тестов).
    #[cfg(test)]
    pub(crate) fn spawn(
        thread_name: &str,
        acquire: impl Fn() -> Option<D> + Send + 'static,
        notify_ready: impl Fn() + Send + 'static,
    ) -> std::io::Result<Self> {
        Self::spawn_validated(thread_name, acquire, |_| true, notify_ready)
    }

    /// Запускает вспомогательный поток с проверкой актуальности полученного drawable.
    /// Если за время `acquire` цель сменилась и `is_current` ложно, буфер отбрасывается
    /// сразу на вспомогательном потоке без помещения в очередь.
    pub(crate) fn spawn_validated(
        thread_name: &str,
        acquire: impl Fn() -> Option<D> + Send + 'static,
        is_current: impl Fn(&D) -> bool + Send + 'static,
        notify_ready: impl Fn() + Send + 'static,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(PrefetchShared {
            state: Mutex::new(PrefetchState {
                ready: None,
                acquire_requested: false,
                acquiring: false,
                primed: false,
                generation: 0,
                retry_on_stale: false,
                last_acquire_failed: false,
                presentation_waiting: false,
                blocking_waiting: false,
                shutdown: false,
            }),
            changed: Condvar::new(),
        });
        thread::Builder::new().name(thread_name.into()).spawn({
            let shared = shared.clone();
            move || run_worker(&shared, acquire, is_current, notify_ready)
        })?;
        Ok(Self { shared })
    }

    /// Готов ли drawable, пригодный по `usable`, не забирая его. Если нет, запрашивает его и
    /// включает сигнал готовности: кадр стоит строить по сигналу, а не на выброс. Пустой
    /// результат прошлого получения тоже даёт `true`, чтобы показ сообщил о нём, как прежде.
    pub(crate) fn poll_ready(&self, usable: impl Fn(&D) -> bool) -> bool {
        let mut state = self.shared.lock();
        state.primed = true;
        let stale = match state.ready.take() {
            Some(drawable) if usable(&drawable) => {
                state.ready = Some(drawable);
                return true;
            }
            stale => stale,
        };
        if stale.is_some() {
            // Освобождаем устаревший drawable вне мьютекса до выставления `acquire_requested`,
            // чтобы при `maximumDrawableCount == 2` поток не вызвал `nextDrawable` раньше
            // возврата буфера в Metal даже при ложном пробуждении condvar.
            drop(state);
            drop(stale);
            state = self.shared.lock();
            if state.ready.as_ref().is_some_and(&usable) {
                return true;
            }
        }
        if state.last_acquire_failed {
            return true;
        }
        state.request_acquire();
        state.presentation_waiting = true;
        drop(state);
        self.shared.changed.notify_all();
        false
    }

    /// Берёт готовый drawable без ожидания. Drawable, для которого `usable` ложно (размер слоя
    /// сменился после взятия), выбрасывается, и запрашивается новый.
    pub(crate) fn try_take(&self, usable: impl Fn(&D) -> bool) -> DrawableTake<D> {
        let mut state = self.shared.lock();
        state.primed = true;
        let stale = match state.ready.take() {
            Some(drawable) if usable(&drawable) => {
                state.request_acquire();
                drop(state);
                self.shared.changed.notify_all();
                return DrawableTake::Ready(drawable);
            }
            stale => stale,
        };
        if stale.is_some() {
            drop(state);
            drop(stale);
            state = self.shared.lock();
            if let Some(drawable) = state.ready.take() {
                if usable(&drawable) {
                    state.request_acquire();
                    drop(state);
                    self.shared.changed.notify_all();
                    return DrawableTake::Ready(drawable);
                }
                drop(state);
                drop(drawable);
                state = self.shared.lock();
            }
        }
        let failed = mem::take(&mut state.last_acquire_failed);
        state.request_acquire();
        state.presentation_waiting = !failed;
        drop(state);
        self.shared.changed.notify_all();
        if failed {
            DrawableTake::Unavailable
        } else {
            DrawableTake::NotReady
        }
    }

    /// Ждёт drawable, пригодный по `usable`, не дольше `timeout`. Нужен синхронным кадрам
    /// (`presentsWithTransaction`): они не ждут сигнала готовности, но и бесконечно ждать не
    /// могут. Предыдущий drawable освобождается лишь после фиксации транзакции, которую держит
    /// сам главный поток внутри синхронного кадра, и вспомогательный поток стоит в `nextDrawable`
    /// до секунды. По истечении срока ответ `NotReady`: показ откладывается и повторяется по
    /// сигналу готовности. Пустой результат источника даёт `Unavailable`.
    pub(crate) fn take_blocking(
        &self,
        usable: impl Fn(&D) -> bool,
        timeout: Duration,
    ) -> DrawableTake<D> {
        let deadline = Instant::now() + timeout;
        let mut state = self.shared.lock();
        state.primed = true;
        loop {
            match state.ready.take() {
                Some(drawable) if usable(&drawable) => {
                    // В синхронном режиме (`presentsWithTransaction`) не запрашиваем следующий
                    // буфер сразу: при живом ресайзе размер изменится раньше фиксации транзакции,
                    // а при возврате в асинхронный режим буфер запросит `prefetch_if_idle`.
                    return DrawableTake::Ready(drawable);
                }
                Some(stale) => {
                    drop(state);
                    drop(stale);
                    state = self.shared.lock();
                    continue;
                }
                None => {}
            }
            if mem::take(&mut state.last_acquire_failed) {
                state.blocking_waiting = false;
                return DrawableTake::Unavailable;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                state.blocking_waiting = false;
                state.request_acquire();
                state.presentation_waiting = true;
                drop(state);
                self.shared.changed.notify_all();
                return DrawableTake::NotReady;
            }
            state.request_acquire();
            state.blocking_waiting = true;
            self.shared.changed.notify_all();
            state = self
                .shared
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
            state.blocking_waiting = false;
        }
    }

    /// Уведомляет о смене цели (размера слоя): сбрасывает устаревший буфер до пробуждения
    /// потока и при `prefetch_next` тихо запускает фоновое получение под новый размер без
    /// включения `presentation_waiting`.
    pub(crate) fn invalidate_target(&self, usable: impl Fn(&D) -> bool, prefetch_next: bool) {
        let mut state = self.shared.lock();
        state.generation = state.generation.wrapping_add(1);
        state.last_acquire_failed = false;
        let stale = match state.ready.take() {
            Some(drawable) if usable(&drawable) => {
                state.ready = Some(drawable);
                state.retry_on_stale = false;
                return;
            }
            stale => stale,
        };
        if stale.is_some() {
            drop(state);
            drop(stale);
            state = self.shared.lock();
            if state.ready.as_ref().is_some_and(&usable) {
                state.retry_on_stale = false;
                return;
            }
        }
        let should_prefetch = prefetch_next && state.primed;
        if state.acquiring {
            state.retry_on_stale = should_prefetch;
            return;
        }
        state.retry_on_stale = false;
        if should_prefetch {
            state.request_acquire();
            drop(state);
            self.shared.changed.notify_all();
        } else if !state.presentation_waiting && !state.blocking_waiting {
            state.acquire_requested = false;
        }
    }

    /// Тихо запрашивает следующий буфер, если предвыборка уже активна и свободного буфера нет.
    pub(crate) fn prefetch_if_idle(&self) {
        let mut state = self.shared.lock();
        if state.primed && state.ready.is_none() && !state.acquiring {
            state.acquire_requested = true;
            drop(state);
            self.shared.changed.notify_all();
        }
    }
}

impl<D: Send + 'static> Drop for DrawablePrefetcher<D> {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.shutdown = true;
        let ready = state.ready.take();
        drop(state);
        self.shared.changed.notify_all();
        drop(ready);
    }
}

fn run_worker<D>(
    shared: &PrefetchShared<D>,
    acquire: impl Fn() -> Option<D>,
    is_current: impl Fn(&D) -> bool,
    notify_ready: impl Fn(),
) {
    loop {
        let started_generation = {
            let mut state = shared.lock();
            while !state.acquire_requested && !state.shutdown {
                state = shared
                    .changed
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            if state.shutdown {
                return;
            }
            state.acquire_requested = false;
            state.retry_on_stale = false;
            state.acquiring = true;
            state.generation
        };

        let drawable = acquire();

        let mut state = shared.lock();
        if state.shutdown {
            state.acquiring = false;
            drop(state);
            drop(drawable);
            return;
        }
        match drawable {
            Some(drawable) => {
                if state.generation != started_generation && !is_current(&drawable) {
                    let should_retry = state.retry_on_stale
                        || state.presentation_waiting
                        || state.blocking_waiting
                        || state.acquire_requested;
                    state.retry_on_stale = false;
                    state.acquiring = false;
                    drop(state);
                    drop(drawable);
                    if should_retry {
                        let mut state = shared.lock();
                        if !state.shutdown {
                            state.request_acquire();
                        }
                    }
                    continue;
                }
                state.retry_on_stale = false;
                state.acquiring = false;
                state.ready = Some(drawable);
            }
            None => {
                if state.generation != started_generation && state.retry_on_stale {
                    state.retry_on_stale = false;
                    state.acquiring = false;
                    state.request_acquire();
                    continue;
                }
                state.retry_on_stale = false;
                state.acquiring = false;
                state.last_acquire_failed = state.presentation_waiting || state.blocking_waiting;
            }
        }
        let notify = mem::take(&mut state.presentation_waiting);
        drop(state);
        shared.changed.notify_all();
        if notify {
            notify_ready();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{
            atomic::{AtomicUsize, Ordering},
            mpsc,
        },
        time::Duration,
    };

    const TIMEOUT: Duration = Duration::from_secs(5);

    /// Источник, выдающий drawable только по команде теста: так видно, что главный поток
    /// не ждёт, пока источник заблокирован.
    struct ScriptedSource {
        acquire_started: mpsc::Receiver<()>,
        release: mpsc::Sender<Option<u32>>,
        ready_signals: mpsc::Receiver<()>,
        acquire_calls: Arc<AtomicUsize>,
    }

    fn scripted_prefetcher() -> (DrawablePrefetcher<u32>, ScriptedSource) {
        let (started_sender, acquire_started) = mpsc::channel();
        let (release, release_receiver) = mpsc::channel::<Option<u32>>();
        let (ready_sender, ready_signals) = mpsc::channel();
        let acquire_calls = Arc::new(AtomicUsize::new(0));
        let release_receiver = Mutex::new(release_receiver);
        let prefetcher = DrawablePrefetcher::spawn(
            "test-drawable-prefetch",
            {
                let acquire_calls = acquire_calls.clone();
                move || {
                    acquire_calls.fetch_add(1, Ordering::SeqCst);
                    started_sender.send(()).ok();
                    release_receiver
                        .lock()
                        .ok()?
                        .recv_timeout(TIMEOUT)
                        .ok()
                        .flatten()
                }
            },
            move || {
                ready_sender.send(()).ok();
            },
        )
        .expect("spawn prefetch thread");
        (
            prefetcher,
            ScriptedSource {
                acquire_started,
                release,
                ready_signals,
                acquire_calls,
            },
        )
    }

    impl ScriptedSource {
        fn wait_acquire_started(&self) {
            self.acquire_started
                .recv_timeout(TIMEOUT)
                .expect("source acquisition started");
        }

        fn complete(&self, drawable: Option<u32>) {
            self.release.send(drawable).expect("source is waiting");
        }

        fn wait_ready_signal(&self) {
            self.ready_signals
                .recv_timeout(TIMEOUT)
                .expect("ready signal delivered");
        }

        fn assert_no_ready_signal(&self) {
            assert!(
                self.ready_signals
                    .recv_timeout(Duration::from_millis(50))
                    .is_err(),
                "unexpected ready signal"
            );
        }
    }

    fn wait_until_ready(prefetcher: &DrawablePrefetcher<u32>) {
        let state = prefetcher.shared.lock();
        let (_state, timeout) = prefetcher
            .shared
            .changed
            .wait_timeout_while(state, TIMEOUT, |state| state.ready.is_none())
            .expect("prefetch state lock");
        assert!(!timeout.timed_out(), "drawable was not prefetched");
    }

    /// Первая попытка откладывает показ, источник выдаёт `drawable`, приходит сигнал.
    fn prime(prefetcher: &DrawablePrefetcher<u32>, source: &ScriptedSource, drawable: u32) {
        assert_eq!(prefetcher.try_take(|_| true), DrawableTake::NotReady);
        source.wait_acquire_started();
        source.complete(Some(drawable));
        source.wait_ready_signal();
    }

    #[test]
    fn async_drawable_is_disabled_only_by_exact_zero() {
        use std::ffi::OsStr;
        assert!(parse_async_drawable(None));
        for value in ["", "1", "true", "no", " 0", "0 ", "2"] {
            assert!(parse_async_drawable(Some(OsStr::new(value))), "{value:?}");
        }
        assert!(!parse_async_drawable(Some(OsStr::new("0"))));
    }

    #[test]
    fn first_take_requests_drawable_and_signals_when_ready() {
        let (prefetcher, source) = scripted_prefetcher();
        assert!(
            source
                .acquire_started
                .recv_timeout(Duration::from_millis(50))
                .is_err(),
            "source was called before the first take"
        );

        assert_eq!(prefetcher.try_take(|_| true), DrawableTake::NotReady);
        source.wait_acquire_started();
        assert_eq!(prefetcher.try_take(|_| true), DrawableTake::NotReady);

        source.complete(Some(1));
        source.wait_ready_signal();
        assert_eq!(prefetcher.try_take(|_| true), DrawableTake::Ready(1));
    }

    #[test]
    fn poll_without_drawable_requests_it_and_signals_without_consuming() {
        let (prefetcher, source) = scripted_prefetcher();
        assert!(!prefetcher.poll_ready(|_| true));
        source.wait_acquire_started();
        assert!(!prefetcher.poll_ready(|_| true));

        source.complete(Some(1));
        source.wait_ready_signal();
        assert!(prefetcher.poll_ready(|_| true));
        assert!(prefetcher.poll_ready(|_| true));
        source.assert_no_ready_signal();
        assert_eq!(prefetcher.try_take(|_| true), DrawableTake::Ready(1));
        assert_eq!(source.acquire_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn poll_replaces_stale_drawable_and_signals() {
        let (prefetcher, source) = scripted_prefetcher();
        prime(&prefetcher, &source, 1);

        assert!(!prefetcher.poll_ready(|drawable| *drawable == 2));
        source.wait_acquire_started();
        source.complete(Some(2));
        source.wait_ready_signal();
        assert!(prefetcher.poll_ready(|drawable| *drawable == 2));
        assert_eq!(
            prefetcher.try_take(|drawable| *drawable == 2),
            DrawableTake::Ready(2)
        );
    }

    #[test]
    fn poll_lets_failed_acquisition_reach_the_frame() {
        let (prefetcher, source) = scripted_prefetcher();
        assert!(!prefetcher.poll_ready(|_| true));
        source.wait_acquire_started();
        source.complete(None);
        source.wait_ready_signal();

        assert!(prefetcher.poll_ready(|_| true));
        assert_eq!(prefetcher.try_take(|_| true), DrawableTake::Unavailable);
    }

    #[test]
    fn prefetched_drawable_is_taken_without_signal_and_next_one_is_requested() {
        let (prefetcher, source) = scripted_prefetcher();
        prime(&prefetcher, &source, 1);
        assert_eq!(prefetcher.try_take(|_| true), DrawableTake::Ready(1));

        source.wait_acquire_started();
        source.complete(Some(2));
        wait_until_ready(&prefetcher);
        source.assert_no_ready_signal();
        assert_eq!(prefetcher.try_take(|_| true), DrawableTake::Ready(2));
        source.wait_acquire_started();
        assert_eq!(source.acquire_calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn at_most_one_drawable_is_held_in_advance() {
        let (prefetcher, source) = scripted_prefetcher();
        prime(&prefetcher, &source, 1);

        assert!(
            source
                .acquire_started
                .recv_timeout(Duration::from_millis(50))
                .is_err(),
            "source acquired a second drawable while one was held"
        );
        assert_eq!(source.acquire_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn stale_drawable_is_discarded_and_replaced() {
        let (prefetcher, source) = scripted_prefetcher();
        prime(&prefetcher, &source, 1);

        assert_eq!(
            prefetcher.try_take(|drawable| *drawable == 2),
            DrawableTake::NotReady
        );
        source.wait_acquire_started();
        source.complete(Some(2));
        source.wait_ready_signal();
        assert_eq!(
            prefetcher.try_take(|drawable| *drawable == 2),
            DrawableTake::Ready(2)
        );
    }

    #[test]
    fn failed_acquisition_is_reported_once_without_signal_loop() {
        let (prefetcher, source) = scripted_prefetcher();
        assert_eq!(prefetcher.try_take(|_| true), DrawableTake::NotReady);
        source.wait_acquire_started();
        source.complete(None);
        source.wait_ready_signal();

        assert_eq!(prefetcher.try_take(|_| true), DrawableTake::Unavailable);
        source.wait_acquire_started();
        source.complete(None);
        source.assert_no_ready_signal();

        assert_eq!(prefetcher.try_take(|_| true), DrawableTake::NotReady);
        source.wait_acquire_started();
        source.complete(Some(3));
        source.wait_ready_signal();
        assert_eq!(prefetcher.try_take(|_| true), DrawableTake::Ready(3));
    }

    #[test]
    fn blocking_take_waits_for_usable_drawable() {
        let (prefetcher, source) = scripted_prefetcher();
        prime(&prefetcher, &source, 1);

        thread::scope(|scope| {
            let taken = scope.spawn(|| {
                prefetcher.take_blocking(|drawable| *drawable == 2, Duration::from_secs(5))
            });
            source.wait_acquire_started();
            source.complete(Some(2));
            assert_eq!(
                taken.join().expect("blocking take thread"),
                DrawableTake::Ready(2)
            );
        });
        source.assert_no_ready_signal();
    }

    #[test]
    fn blocking_take_gives_up_after_timeout_and_signals_when_ready() {
        let (prefetcher, source) = scripted_prefetcher();
        let started = Instant::now();
        // Источник не отвечает: так стоит `nextDrawable`, пока предыдущий drawable ждёт транзакции.
        assert_eq!(
            prefetcher.take_blocking(|_| true, Duration::from_millis(30)),
            DrawableTake::NotReady
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        source.wait_acquire_started();
        source.complete(Some(7));
        source.wait_ready_signal();
        assert_eq!(prefetcher.try_take(|_| true), DrawableTake::Ready(7));
    }

    #[test]
    fn blocking_take_reports_failed_acquisition() {
        let (prefetcher, source) = scripted_prefetcher();
        thread::scope(|scope| {
            let taken = scope.spawn(|| prefetcher.take_blocking(|_| true, Duration::from_secs(5)));
            source.wait_acquire_started();
            source.complete(None);
            assert_eq!(
                taken.join().expect("blocking take thread"),
                DrawableTake::Unavailable
            );
        });
    }

    #[test]
    fn drop_releases_held_drawable_and_stops_worker() {
        struct Tracked(Arc<AtomicUsize>);
        impl Drop for Tracked {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicUsize::new(0));
        let acquired = Arc::new(AtomicUsize::new(0));
        let prefetcher = DrawablePrefetcher::spawn(
            "test-drawable-prefetch",
            {
                let dropped = dropped.clone();
                let acquired = acquired.clone();
                move || {
                    acquired.fetch_add(1, Ordering::SeqCst);
                    Some(Tracked(dropped.clone()))
                }
            },
            || {},
        )
        .expect("spawn prefetch thread");
        assert!(matches!(
            prefetcher.try_take(|_| false),
            DrawableTake::NotReady
        ));
        {
            let state = prefetcher.shared.lock();
            let (_state, timeout) = prefetcher
                .shared
                .changed
                .wait_timeout_while(state, TIMEOUT, |state| state.ready.is_none())
                .expect("prefetch state lock");
            assert!(!timeout.timed_out());
        }
        drop(prefetcher);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(acquired.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn invalidate_target_replaces_stale_drawable_quietly_when_not_waiting() {
        let (prefetcher, source) = scripted_prefetcher();
        prime(&prefetcher, &source, 1);

        prefetcher.invalidate_target(|drawable| *drawable == 2, true);
        source.wait_acquire_started();
        source.complete(Some(2));
        wait_until_ready(&prefetcher);
        source.assert_no_ready_signal();
        assert!(prefetcher.poll_ready(|drawable| *drawable == 2));
        assert_eq!(
            prefetcher.try_take(|drawable| *drawable == 2),
            DrawableTake::Ready(2)
        );
    }

    #[test]
    fn invalidate_target_before_prime_does_not_start_acquire() {
        let (prefetcher, source) = scripted_prefetcher();
        prefetcher.invalidate_target(|_| false, true);
        assert!(
            source
                .acquire_started
                .recv_timeout(Duration::from_millis(50))
                .is_err(),
            "invalidate_target before first frame must not start acquire"
        );
    }

    #[test]
    fn worker_discards_in_flight_stale_drawable_and_retries_on_generation_change() {
        let (started_sender, acquire_started) = mpsc::channel();
        let (release, release_receiver) = mpsc::channel::<Option<u32>>();
        let (ready_sender, ready_signals) = mpsc::channel();
        let expected_target = Arc::new(AtomicUsize::new(1));
        let release_receiver = Mutex::new(release_receiver);
        let prefetcher = DrawablePrefetcher::spawn_validated(
            "test-drawable-prefetch-generation",
            move || {
                started_sender.send(()).ok();
                release_receiver
                    .lock()
                    .ok()?
                    .recv_timeout(TIMEOUT)
                    .ok()
                    .flatten()
            },
            {
                let expected_target = expected_target.clone();
                move |drawable: &u32| *drawable as usize == expected_target.load(Ordering::Acquire)
            },
            move || {
                ready_sender.send(()).ok();
            },
        )
        .expect("spawn validated prefetch thread");

        // Первый кадр запускает фоновую предвыборку под размер 1.
        assert_eq!(prefetcher.try_take(|d| *d == 1), DrawableTake::NotReady);
        acquire_started.recv_timeout(TIMEOUT).expect("acquire 1");
        release.send(Some(1)).expect("complete 1");
        ready_signals.recv_timeout(TIMEOUT).expect("ready 1");
        assert_eq!(prefetcher.try_take(|d| *d == 1), DrawableTake::Ready(1));

        // Воркер уже внутри `acquire()` для старого размера 1; меняем размер на 2.
        acquire_started.recv_timeout(TIMEOUT).expect("acquire 2");
        expected_target.store(2, Ordering::Release);
        prefetcher.invalidate_target(|d| *d == 2, true);

        // Старый буфер (1) должен быть отброшен воркером с немедленным повтором без сигнала.
        release.send(Some(1)).expect("complete stale 1");
        acquire_started
            .recv_timeout(TIMEOUT)
            .expect("retry acquire for size 2");
        release.send(Some(2)).expect("complete fresh 2");
        wait_until_ready(&prefetcher);
        assert!(
            ready_signals
                .recv_timeout(Duration::from_millis(50))
                .is_err(),
            "quiet retry must not send spurious ready signal"
        );
        assert!(prefetcher.poll_ready(|d| *d == 2));
        assert_eq!(prefetcher.try_take(|d| *d == 2), DrawableTake::Ready(2));
    }

    #[test]
    fn worker_keeps_waiting_notification_when_retrying_in_flight_stale_drawable() {
        let (started_sender, acquire_started) = mpsc::channel();
        let (release, release_receiver) = mpsc::channel::<Option<u32>>();
        let (ready_sender, ready_signals) = mpsc::channel();
        let expected_target = Arc::new(AtomicUsize::new(2));
        let release_receiver = Mutex::new(release_receiver);
        let prefetcher = DrawablePrefetcher::spawn_validated(
            "test-drawable-prefetch-wait-retry",
            move || {
                started_sender.send(()).ok();
                release_receiver
                    .lock()
                    .ok()?
                    .recv_timeout(TIMEOUT)
                    .ok()
                    .flatten()
            },
            {
                let expected_target = expected_target.clone();
                move |drawable: &u32| *drawable as usize == expected_target.load(Ordering::Acquire)
            },
            move || {
                ready_sender.send(()).ok();
            },
        )
        .expect("spawn validated prefetch thread");

        assert!(!prefetcher.poll_ready(|d| *d == 2));
        acquire_started.recv_timeout(TIMEOUT).expect("acquire 2");

        // Пока главный поток ждёт готовности, размер снова меняется на 3.
        expected_target.store(3, Ordering::Release);
        prefetcher.invalidate_target(|d| *d == 3, true);
        release.send(Some(2)).expect("complete stale 2");

        // До получения актуального буфера (3) сигнал готовности не отправляется.
        acquire_started.recv_timeout(TIMEOUT).expect("acquire 3");
        assert!(
            ready_signals
                .recv_timeout(Duration::from_millis(50))
                .is_err(),
            "must not signal ready for discarded stale drawable"
        );
        release.send(Some(3)).expect("complete fresh 3");
        ready_signals
            .recv_timeout(TIMEOUT)
            .expect("ready signal for fresh drawable");
        assert!(prefetcher.poll_ready(|d| *d == 3));
    }

    #[test]
    fn stale_drawable_is_dropped_before_next_acquire_starts() {
        struct Tracked {
            id: u32,
            dropped: Arc<AtomicUsize>,
        }
        impl Drop for Tracked {
            fn drop(&mut self) {
                self.dropped.fetch_add(1, Ordering::SeqCst);
            }
        }

        let dropped = Arc::new(AtomicUsize::new(0));
        let next_id = Arc::new(AtomicUsize::new(1));
        let (observed_drops_tx, observed_drops_rx) = mpsc::channel::<usize>();
        let (ready_tx, ready_rx) = mpsc::channel();
        let prefetcher = DrawablePrefetcher::spawn(
            "test-drawable-drop-order",
            move || {
                let drops_seen = dropped.load(Ordering::SeqCst);
                observed_drops_tx.send(drops_seen).ok();
                let id = next_id.fetch_add(1, Ordering::SeqCst) as u32;
                Some(Tracked {
                    id,
                    dropped: dropped.clone(),
                })
            },
            move || {
                ready_tx.send(()).ok();
            },
        )
        .expect("spawn drop-order prefetch thread");

        // 1) Первое получение буфера #1.
        assert!(!prefetcher.poll_ready(|d| d.id == 1));
        assert_eq!(
            observed_drops_rx.recv_timeout(TIMEOUT).expect("acquire 1"),
            0
        );
        ready_rx.recv_timeout(TIMEOUT).expect("ready 1");

        // 2) `invalidate_target` обязан освободить буфер #1 до старта `acquire` #2.
        prefetcher.invalidate_target(|d| d.id == 2, true);
        assert_eq!(
            observed_drops_rx.recv_timeout(TIMEOUT).expect("acquire 2"),
            1
        );
        {
            let state = prefetcher.shared.lock();
            let (_state, timeout) = prefetcher
                .shared
                .changed
                .wait_timeout_while(state, TIMEOUT, |state| state.ready.is_none())
                .expect("wait ready 2");
            assert!(!timeout.timed_out());
        }

        // 3) `poll_ready` обязан освободить буфер #2 до старта `acquire` #3.
        assert!(!prefetcher.poll_ready(|d| d.id == 3));
        assert_eq!(
            observed_drops_rx.recv_timeout(TIMEOUT).expect("acquire 3"),
            2
        );
        ready_rx.recv_timeout(TIMEOUT).expect("ready 3");

        // 4) `try_take` обязан освободить буфер #3 до старта `acquire` #4.
        assert!(matches!(
            prefetcher.try_take(|d| d.id == 4),
            DrawableTake::NotReady
        ));
        assert_eq!(
            observed_drops_rx.recv_timeout(TIMEOUT).expect("acquire 4"),
            3
        );
        ready_rx.recv_timeout(TIMEOUT).expect("ready 4");

        // 5) `take_blocking` обязан освободить буфер #4 до старта `acquire` #5.
        let taken = prefetcher.take_blocking(|d| d.id == 5, TIMEOUT);
        assert!(matches!(taken, DrawableTake::Ready(ref d) if d.id == 5));
        assert_eq!(
            observed_drops_rx.recv_timeout(TIMEOUT).expect("acquire 5"),
            4
        );
    }

    #[test]
    fn take_blocking_does_not_prefetch_next_until_prefetch_if_idle() {
        let (prefetcher, source) = scripted_prefetcher();
        prime(&prefetcher, &source, 1);

        assert_eq!(
            prefetcher.take_blocking(|drawable| *drawable == 1, TIMEOUT),
            DrawableTake::Ready(1)
        );
        assert!(
            source
                .acquire_started
                .recv_timeout(Duration::from_millis(50))
                .is_err(),
            "take_blocking must not eagerly prefetch next drawable during sync transaction"
        );

        prefetcher.prefetch_if_idle();
        source.wait_acquire_started();
        source.complete(Some(2));
        wait_until_ready(&prefetcher);
        source.assert_no_ready_signal();
        assert!(prefetcher.poll_ready(|drawable| *drawable == 2));
    }
}
