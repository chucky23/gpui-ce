//! Синхронизация кадров окон macOS на основе `CVDisplayLink`.
//!
//! `CVDisplayLinkStop` лишь помечает поток CoreVideo на остановку и возвращает управление сразу,
//! поэтому прямое освобождение `CVDisplayLink` или `dispatch_source` гоняется с запоздавшим
//! обратным вызовом и приводит к падениям (`CVHWTime::reset`, `dispatch_source_merge_data`).
//! Чтобы исключить и гонки, и утечку ресурсов на каждом скрытии/ресайзе окна, один бессмертный
//! `CVDisplayLink` на дисплей хранится в статическом реестре, а окна подписываются на него.

use anyhow::Result;
use core_graphics::display::CGDirectDisplayID;
use dispatch2::{
    _dispatch_source_type_data_add, DispatchObject, DispatchQueue, DispatchRetained, DispatchSource,
};
use std::{
    collections::{BTreeMap, btree_map},
    ffi::c_void,
    sync::{Mutex, MutexGuard, PoisonError},
};
use util::ResultExt;

// Используем `std::sync::Mutex` намеренно: на macOS он опирается на `os_unfair_lock` с наследованием
// приоритета, что предотвращает инверсию между высокоприоритетным потоком CoreVideo и главным потоком.
static REGISTRY: Mutex<Registry> = Mutex::new(Registry::new());

struct Registry {
    displays: BTreeMap<CGDirectDisplayID, DisplayEntry>,
    next_subscriber_id: u64,
}

impl Registry {
    const fn new() -> Self {
        Self {
            displays: BTreeMap::new(),
            next_subscriber_id: 0,
        }
    }
}

struct DisplayEntry {
    link: sys::DisplayLink,
    running: bool,
    subscribers: Vec<(SubscriberId, DispatchRetained<DispatchSource>)>,
    #[cfg(feature = "frame-trace")]
    callback_count: u64,
    #[cfg(feature = "frame-trace")]
    latest_trace: Option<DisplayLinkTraceSnapshot>,
}

// SAFETY: `sys::DisplayLink` и `DispatchRetained<DispatchSource>` — потокобезопасные дескрипторы
// CoreVideo и GCD со счётчиком ссылок, все изменения записи сериализованы мьютексом `REGISTRY`.
unsafe impl Send for DisplayEntry {}

#[derive(Copy, Clone, PartialEq, Eq)]
struct SubscriberId(u64);

#[cfg(feature = "frame-trace")]
#[derive(Clone, Copy)]
struct DisplayLinkTraceSnapshot {
    callback_host_time: u64,
    current_host_time_raw: u64,
    output_host_time_raw: u64,
    video_refresh_period: i64,
    video_time_scale: i32,
    rate_scalar: f64,
    current_valid: bool,
    output_valid: bool,
    refresh_valid: bool,
    sequence: u64,
    callback_count: u64,
}

#[cfg(feature = "frame-trace")]
fn frame_trace_delivery(
    display_id: CGDirectDisplayID,
    snapshot: DisplayLinkTraceSnapshot,
    last_delivered_callback_count: u64,
    main_queue_delivery_time_ns: u64,
) -> Option<crate::frame_trace::FrameTraceDisplayTick> {
    if snapshot.callback_count <= last_delivered_callback_count {
        return None;
    }
    let refresh_period_ns = snapshot
        .refresh_valid
        .then(|| {
            (snapshot.video_refresh_period as f64 * 1_000_000_000.0
                / snapshot.video_time_scale as f64
                / snapshot.rate_scalar)
                .round() as u64
        })
        .unwrap_or_default();
    let mut flags = 0;
    if !snapshot.current_valid {
        flags |= crate::frame_trace::FLAG_DISPLAY_CURRENT_INVALID;
    }
    if !snapshot.output_valid {
        flags |= crate::frame_trace::FLAG_DISPLAY_TARGET_INVALID;
    }
    if !snapshot.refresh_valid || refresh_period_ns == 0 {
        flags |= crate::frame_trace::FLAG_DISPLAY_REFRESH_INVALID;
    }
    Some(crate::frame_trace::FrameTraceDisplayTick {
        display_id,
        sequence: snapshot.sequence,
        worker_callback_time_ns: crate::frame_trace::mach_ticks_to_ns(snapshot.callback_host_time),
        current_host_time_raw: snapshot.current_host_time_raw,
        output_host_time_raw: snapshot.output_host_time_raw,
        video_refresh_period: snapshot.video_refresh_period,
        video_time_scale: snapshot.video_time_scale,
        rate_scalar: snapshot.rate_scalar,
        refresh_period_ns,
        main_queue_delivery_time_ns,
        coalesced_count: snapshot
            .callback_count
            .saturating_sub(last_delivered_callback_count),
        flags,
    })
}

fn lock_registry() -> MutexGuard<'static, Registry> {
    // Паника внутри `extern "C"` обратного вызова CoreVideo аварийно завершает процесс,
    // а инварианты карты сохраняются и после отравления мьютекса.
    REGISTRY.lock().unwrap_or_else(PoisonError::into_inner)
}

fn debug_assert_main_thread() {
    #[cfg(debug_assertions)]
    {
        use objc2_foundation::NSThread;
        let is_main_thread = NSThread::isMainThread_class();
        debug_assert!(
            is_main_thread,
            "мутации реестра DisplayLink должны выполняться на главном потоке"
        );
    }
}

unsafe extern "C" fn display_link_output_callback(
    _display_link_out: *mut sys::CVDisplayLink,
    _current_time: *const sys::CVTimeStamp,
    _output_time: *const sys::CVTimeStamp,
    _flags_in: i64,
    _flags_out: *mut i64,
    display_id: *mut c_void,
) -> i32 {
    let display_id = display_id as usize as CGDirectDisplayID;

    #[cfg(feature = "frame-trace")]
    let raw_timing = unsafe {
        let current_time = _current_time.as_ref();
        let output_time = _output_time.as_ref();
        // SAFETY: mach_absolute_time не имеет предусловий.
        let callback_host_time = mach2::mach_time::mach_absolute_time();
        let current_valid =
            current_time.is_some_and(|time| time.flags & sys::kCVTimeStampHostTimeValid != 0);
        let output_valid =
            output_time.is_some_and(|time| time.flags & sys::kCVTimeStampHostTimeValid != 0);
        let refresh_valid = output_time.is_some_and(|time| {
            time.flags & sys::kCVTimeStampVideoRefreshPeriodValid != 0
                && time.flags & sys::kCVTimeStampRateScalarValid != 0
                && time.video_refresh_period > 0
                && time.video_time_scale > 0
                && time.rate_scalar.is_finite()
                && time.rate_scalar > 0.0
        });
        (
            callback_host_time,
            current_time.map_or(0, |time| time.host_time),
            output_time.map_or(0, |time| time.host_time),
            output_time.map_or(0, |time| time.video_refresh_period),
            output_time.map_or(0, |time| time.video_time_scale),
            output_time.map_or(0.0, |time| time.rate_scalar),
            current_valid,
            output_valid,
            refresh_valid,
        )
    };

    let mut registry = lock_registry();
    if let Some(entry) = registry.displays.get_mut(&display_id) {
        if entry.subscribers.is_empty() {
            return 0;
        }
        #[cfg(feature = "frame-trace")]
        {
            entry.callback_count += 1;
            let (
                callback_host_time,
                current_host_time_raw,
                output_host_time_raw,
                video_refresh_period,
                video_time_scale,
                rate_scalar,
                current_valid,
                output_valid,
                refresh_valid,
            ) = raw_timing;
            entry.latest_trace = Some(DisplayLinkTraceSnapshot {
                callback_host_time,
                current_host_time_raw,
                output_host_time_raw,
                video_refresh_period,
                video_time_scale,
                rate_scalar,
                current_valid,
                output_valid,
                refresh_valid,
                sequence: crate::frame_trace::next_display_tick_sequence_id(),
                callback_count: entry.callback_count,
            });
        }
        for (_, frame_requests) in &entry.subscribers {
            frame_requests.merge_data(1);
        }
    }
    0
}

struct Subscription {
    subscriber_id: SubscriberId,
    #[cfg(feature = "frame-trace")]
    initial_callback_count: u64,
}

fn subscribe(
    display_id: CGDirectDisplayID,
    frame_requests: DispatchRetained<DispatchSource>,
) -> Result<Subscription> {
    debug_assert_main_thread();

    let needs_link = !lock_registry().displays.contains_key(&display_id);
    let new_link = if needs_link {
        // Вызовы CoreVideo выполняем вне блокировки `REGISTRY`, чтобы избежать взаимной блокировки
        // с внутренними мьютексами `CVDisplayLink`, которые могут удерживаться в его IO-потоке.
        Some(unsafe {
            sys::DisplayLink::new(
                display_id,
                display_link_output_callback,
                display_id as usize as *mut c_void,
            )?
        })
    } else {
        None
    };

    let (subscription, link_to_start) = {
        let mut registry = lock_registry();
        let registry = &mut *registry;
        let subscriber_id = SubscriberId(registry.next_subscriber_id);
        registry.next_subscriber_id += 1;
        let entry = match (registry.displays.entry(display_id), new_link) {
            // Незапущенный `new_link` не имеет IO-потока, поэтому его освобождение безопасно.
            (btree_map::Entry::Occupied(entry), _) => entry.into_mut(),
            (btree_map::Entry::Vacant(vacant), Some(link)) => vacant.insert(DisplayEntry {
                link,
                running: false,
                subscribers: Vec::new(),
                #[cfg(feature = "frame-trace")]
                callback_count: 0,
                #[cfg(feature = "frame-trace")]
                latest_trace: None,
            }),
            (btree_map::Entry::Vacant(_), None) => {
                anyhow::bail!("display link registry entry vanished for display {display_id}");
            }
        };
        entry.subscribers.push((subscriber_id, frame_requests));
        #[cfg(feature = "frame-trace")]
        let initial_callback_count = entry.callback_count;
        let link_to_start = if entry.running {
            None
        } else {
            entry.running = true;
            Some(entry.link.clone())
        };
        (
            Subscription {
                subscriber_id,
                #[cfg(feature = "frame-trace")]
                initial_callback_count,
            },
            link_to_start,
        )
    };

    if let Some(mut link) = link_to_start
        && let Err(error) = unsafe { link.start() }
    {
        let mut registry = lock_registry();
        if let Some(entry) = registry.displays.get_mut(&display_id) {
            entry
                .subscribers
                .retain(|(id, _)| *id != subscription.subscriber_id);
            if entry.subscribers.is_empty() {
                entry.running = false;
            }
        }
        return Err(error);
    }

    Ok(subscription)
}

fn unsubscribe(display_id: CGDirectDisplayID, subscriber_id: SubscriberId) {
    debug_assert_main_thread();

    let link_to_stop = {
        let mut registry = lock_registry();
        let Some(entry) = registry.displays.get_mut(&display_id) else {
            return;
        };
        entry.subscribers.retain(|(id, _)| *id != subscriber_id);
        if entry.subscribers.is_empty() && entry.running {
            entry.running = false;
            Some(entry.link.clone())
        } else {
            None
        }
    };

    if let Some(mut link) = link_to_stop {
        unsafe { link.stop().log_err() };
    }
}

pub struct WindowFrameSource {
    frame_requests: DispatchRetained<DispatchSource>,
    registration: Option<(CGDirectDisplayID, SubscriberId)>,
    #[cfg(feature = "frame-trace")]
    last_delivered_callback_count: u64,
}

impl WindowFrameSource {
    pub fn new(data: *mut c_void, callback: extern "C" fn(*mut c_void)) -> Self {
        let frame_requests = unsafe {
            let frame_requests = DispatchSource::new(
                &raw const _dispatch_source_type_data_add as *mut _,
                0,
                0,
                Some(DispatchQueue::main()),
            );
            frame_requests.set_context(data);
            frame_requests.set_event_handler_f(callback);
            // Источник нужно активировать до возможного Drop: уничтожение приостановленного
            // `dispatch_source` приводит к неопределённому поведению в libdispatch.
            frame_requests.resume();
            frame_requests
        };
        Self {
            frame_requests,
            registration: None,
            #[cfg(feature = "frame-trace")]
            last_delivered_callback_count: 0,
        }
    }

    pub fn start(&mut self, display_id: CGDirectDisplayID) -> Result<()> {
        if self
            .registration
            .is_some_and(|(current_display_id, _)| current_display_id == display_id)
        {
            return Ok(());
        }
        self.stop();
        let subscription = subscribe(display_id, self.frame_requests.clone())?;
        self.registration = Some((display_id, subscription.subscriber_id));
        #[cfg(feature = "frame-trace")]
        {
            self.last_delivered_callback_count = subscription.initial_callback_count;
        }
        Ok(())
    }

    pub fn stop(&mut self) {
        if let Some((display_id, subscriber_id)) = self.registration.take() {
            unsubscribe(display_id, subscriber_id);
        }
    }

    pub fn is_running(&self) -> bool {
        self.registration.is_some()
    }

    pub fn request_frame(&self) {
        if self.registration.is_some() {
            self.frame_requests.merge_data(1);
        }
    }

    #[cfg(feature = "frame-trace")]
    pub(crate) fn take_trace_delivery(
        &mut self,
    ) -> Option<crate::frame_trace::FrameTraceDisplayTick> {
        let (display_id, _) = self.registration?;
        let snapshot = lock_registry()
            .displays
            .get(&display_id)
            .and_then(|entry| entry.latest_trace)?;
        let tick = frame_trace_delivery(
            display_id,
            snapshot,
            self.last_delivered_callback_count,
            crate::frame_trace::monotonic_time_ns(),
        )?;
        self.last_delivered_callback_count = snapshot.callback_count;
        Some(tick)
    }
}

impl Drop for WindowFrameSource {
    fn drop(&mut self) {
        self.stop();
        // После отписки IO-поток больше не видит источник, а отмена гарантирует, что обработчик
        // не вызовется с указателем на уже освобождаемый `native_view`.
        self.frame_requests.cancel();
    }
}

#[cfg(all(test, feature = "frame-trace"))]
mod frame_trace_tests {
    use super::*;

    fn snapshot(callback_count: u64) -> DisplayLinkTraceSnapshot {
        DisplayLinkTraceSnapshot {
            callback_host_time: 10,
            current_host_time_raw: 20,
            output_host_time_raw: 30,
            video_refresh_period: 1,
            video_time_scale: 60,
            rate_scalar: 1.0,
            current_valid: true,
            output_valid: true,
            refresh_valid: true,
            sequence: 40,
            callback_count,
        }
    }

    #[test]
    fn frame_trace_delivery_reports_coalesced_callbacks_without_reusing_state() {
        let tick = frame_trace_delivery(7, snapshot(4), 1, 50).unwrap();
        assert_eq!(tick.display_id, 7);
        assert_eq!(tick.sequence, 40);
        assert_eq!(tick.coalesced_count, 3);
        assert_eq!(tick.main_queue_delivery_time_ns, 50);
        assert_eq!(tick.refresh_period_ns, 16_666_667);
        assert!(frame_trace_delivery(7, snapshot(4), 4, 51).is_none());
    }

    #[test]
    fn frame_trace_delivery_ignores_ticks_recorded_before_subscription_baseline() {
        assert!(frame_trace_delivery(7, snapshot(500), 500, 51).is_none());
        let tick = frame_trace_delivery(7, snapshot(501), 500, 52).unwrap();
        assert_eq!(tick.coalesced_count, 1);
    }

    #[test]
    fn frame_trace_delivery_marks_current_target_and_refresh_independently_invalid() {
        let mut invalid = snapshot(1);
        invalid.current_valid = false;
        invalid.output_valid = false;
        invalid.refresh_valid = false;
        let tick = frame_trace_delivery(9, invalid, 0, 60).unwrap();
        assert_ne!(
            tick.flags & crate::frame_trace::FLAG_DISPLAY_CURRENT_INVALID,
            0
        );
        assert_ne!(
            tick.flags & crate::frame_trace::FLAG_DISPLAY_TARGET_INVALID,
            0
        );
        assert_ne!(
            tick.flags & crate::frame_trace::FLAG_DISPLAY_REFRESH_INVALID,
            0
        );
        assert_eq!(tick.refresh_period_ns, 0);
        assert_eq!(tick.current_host_time_raw, 20);
        assert_eq!(tick.output_host_time_raw, 30);
    }
}

mod sys {
    //! Derived from display-link crate under the following license:
    //! <https://github.com/BrainiumLLC/display-link/blob/master/LICENSE-MIT>
    //! Apple docs: [CVDisplayLink](https://developer.apple.com/documentation/corevideo/cvdisplaylinkoutputcallback?language=objc)
    #![allow(dead_code, non_upper_case_globals)]

    use anyhow::Result;
    use core_graphics::display::CGDirectDisplayID;
    use foreign_types::{ForeignType, foreign_type};
    use std::{
        ffi::c_void,
        fmt::{self, Debug, Formatter},
    };

    #[derive(Debug)]
    pub enum CVDisplayLink {}

    foreign_type! {
        pub unsafe type DisplayLink {
            type CType = CVDisplayLink;
            fn drop = CVDisplayLinkRelease;
            fn clone = CVDisplayLinkRetain;
        }
    }

    impl Debug for DisplayLink {
        fn fmt(&self, formatter: &mut Formatter) -> fmt::Result {
            formatter
                .debug_tuple("DisplayLink")
                .field(&self.as_ptr())
                .finish()
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(crate) struct CVTimeStamp {
        pub version: u32,
        pub video_time_scale: i32,
        pub video_time: i64,
        pub host_time: u64,
        pub rate_scalar: f64,
        pub video_refresh_period: i64,
        pub smpte_time: CVSMPTETime,
        pub flags: u64,
        pub reserved: u64,
    }

    pub type CVTimeStampFlags = u64;

    pub const kCVTimeStampVideoTimeValid: CVTimeStampFlags = 1 << 0;
    pub const kCVTimeStampHostTimeValid: CVTimeStampFlags = 1 << 1;
    pub const kCVTimeStampSMPTETimeValid: CVTimeStampFlags = 1 << 2;
    pub const kCVTimeStampVideoRefreshPeriodValid: CVTimeStampFlags = 1 << 3;
    pub const kCVTimeStampRateScalarValid: CVTimeStampFlags = 1 << 4;
    pub const kCVTimeStampTopField: CVTimeStampFlags = 1 << 16;
    pub const kCVTimeStampBottomField: CVTimeStampFlags = 1 << 17;
    pub const kCVTimeStampVideoHostTimeValid: CVTimeStampFlags =
        kCVTimeStampVideoTimeValid | kCVTimeStampHostTimeValid;
    pub const kCVTimeStampIsInterlaced: CVTimeStampFlags =
        kCVTimeStampTopField | kCVTimeStampBottomField;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub(crate) struct CVSMPTETime {
        pub subframes: i16,
        pub subframe_divisor: i16,
        pub counter: u32,
        pub time_type: u32,
        pub flags: u32,
        pub hours: i16,
        pub minutes: i16,
        pub seconds: i16,
        pub frames: i16,
    }

    pub type CVSMPTETimeType = u32;

    pub const kCVSMPTETimeType24: CVSMPTETimeType = 0;
    pub const kCVSMPTETimeType25: CVSMPTETimeType = 1;
    pub const kCVSMPTETimeType30Drop: CVSMPTETimeType = 2;
    pub const kCVSMPTETimeType30: CVSMPTETimeType = 3;
    pub const kCVSMPTETimeType2997: CVSMPTETimeType = 4;
    pub const kCVSMPTETimeType2997Drop: CVSMPTETimeType = 5;
    pub const kCVSMPTETimeType60: CVSMPTETimeType = 6;
    pub const kCVSMPTETimeType5994: CVSMPTETimeType = 7;

    pub type CVSMPTETimeFlags = u32;

    pub const kCVSMPTETimeValid: CVSMPTETimeFlags = 1 << 0;
    pub const kCVSMPTETimeRunning: CVSMPTETimeFlags = 1 << 1;

    pub type CVDisplayLinkOutputCallback = unsafe extern "C" fn(
        display_link_out: *mut CVDisplayLink,
        // A pointer to the current timestamp. This represents the timestamp when the callback is called.
        current_time: *const CVTimeStamp,
        // A pointer to the output timestamp. This represents the timestamp for when the frame will be displayed.
        output_time: *const CVTimeStamp,
        // Unused
        flags_in: i64,
        // Unused
        flags_out: *mut i64,
        // A pointer to app-defined data.
        display_link_context: *mut c_void,
    ) -> i32;

    #[link(name = "CoreFoundation", kind = "framework")]
    #[link(name = "CoreVideo", kind = "framework")]
    #[allow(improper_ctypes, unknown_lints, clippy::duplicated_attributes)]
    unsafe extern "C" {
        pub fn CVDisplayLinkCreateWithActiveCGDisplays(
            display_link_out: *mut *mut CVDisplayLink,
        ) -> i32;
        pub fn CVDisplayLinkSetCurrentCGDisplay(
            display_link: &mut DisplayLinkRef,
            display_id: u32,
        ) -> i32;
        pub fn CVDisplayLinkSetOutputCallback(
            display_link: &mut DisplayLinkRef,
            callback: CVDisplayLinkOutputCallback,
            user_info: *mut c_void,
        ) -> i32;
        pub fn CVDisplayLinkStart(display_link: &mut DisplayLinkRef) -> i32;
        pub fn CVDisplayLinkStop(display_link: &mut DisplayLinkRef) -> i32;
        pub fn CVDisplayLinkRelease(display_link: *mut CVDisplayLink);
        pub fn CVDisplayLinkRetain(display_link: *mut CVDisplayLink) -> *mut CVDisplayLink;
    }

    impl DisplayLink {
        /// Apple docs: [CVDisplayLinkCreateWithCGDisplay](https://developer.apple.com/documentation/corevideo/1456981-cvdisplaylinkcreatewithcgdisplay?language=objc)
        pub unsafe fn new(
            display_id: CGDirectDisplayID,
            callback: CVDisplayLinkOutputCallback,
            user_info: *mut c_void,
        ) -> Result<Self> {
            unsafe {
                let mut display_link: *mut CVDisplayLink = 0 as _;

                let code = CVDisplayLinkCreateWithActiveCGDisplays(&mut display_link);
                anyhow::ensure!(code == 0, "could not create display link, code: {}", code);

                let mut display_link = DisplayLink::from_ptr(display_link);

                let code = CVDisplayLinkSetOutputCallback(&mut display_link, callback, user_info);
                anyhow::ensure!(code == 0, "could not set output callback, code: {}", code);

                let code = CVDisplayLinkSetCurrentCGDisplay(&mut display_link, display_id);
                anyhow::ensure!(
                    code == 0,
                    "could not assign display to display link, code: {}",
                    code
                );

                Ok(display_link)
            }
        }
    }

    impl DisplayLinkRef {
        /// Apple docs: [CVDisplayLinkStart](https://developer.apple.com/documentation/corevideo/1457193-cvdisplaylinkstart?language=objc)
        pub unsafe fn start(&mut self) -> Result<()> {
            unsafe {
                let code = CVDisplayLinkStart(self);
                anyhow::ensure!(code == 0, "could not start display link, code: {}", code);
                Ok(())
            }
        }

        /// Apple docs: [CVDisplayLinkStop](https://developer.apple.com/documentation/corevideo/1457281-cvdisplaylinkstop?language=objc)
        pub unsafe fn stop(&mut self) -> Result<()> {
            unsafe {
                let code = CVDisplayLinkStop(self);
                anyhow::ensure!(code == 0, "could not stop display link, code: {}", code);
                Ok(())
            }
        }
    }
}
