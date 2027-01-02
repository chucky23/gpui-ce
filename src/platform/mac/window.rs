use super::accessibility::MacAccessibility;
use super::{
    BoolExt, Id, MacDisplay, NIL, NSRangeExt, NSStringExt, get_ivar, ns_string, renderer, set_ivar,
};
use crate::{
    AnyWindowHandle, Bounds, Capslock, CursorStyle, ExternalPaths, FileDropEvent,
    ForegroundExecutor, KeyDownEvent, Keystroke, Modifiers, ModifiersChangedEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, PlatformAtlas, PlatformDisplay,
    PlatformInput, PlatformWindow, Point, PromptButton, PromptLevel, RequestFrameOptions,
    SharedString, Size, SystemWindowTab, Timer, WindowAppearance, WindowBackgroundAppearance,
    WindowBounds, WindowControlArea, WindowFrameSource, WindowKind, WindowParams,
    platform::PlatformInputHandler, point, px, size,
};
use block2::RcBlock;
use core_graphics::display::CGDirectDisplayID;
use ctor::ctor;
use futures::channel::oneshot;
use objc2::{
    MainThreadMarker, class, msg_send,
    rc::{Retained, autoreleasepool},
    runtime::{AnyClass, AnyObject, AnyProtocol, Bool, ClassBuilder, Sel},
    sel,
};
#[allow(deprecated)]
use objc2_app_kit::NSFilenamesPboardType;
use objc2_app_kit::{
    NSAlert, NSAlertStyle, NSApplicationPresentationOptions, NSAutoresizingMaskOptions,
    NSBackingStoreType, NSBeep, NSButton, NSCursorFrameResizeDirections,
    NSCursorFrameResizePosition, NSEventModifierFlags, NSModalResponse, NSRequestUserAttentionType,
    NSView, NSViewLayerContentsRedrawPolicy, NSVisualEffectMaterial, NSVisualEffectState, NSWindow,
    NSWindowButton, NSWindowCollectionBehavior, NSWindowOcclusionState, NSWindowOrderingMode,
    NSWindowStyleMask, NSWindowTitleVisibility,
};
use objc2_foundation::{
    NSInteger, NSNotFound, NSOperatingSystemVersion, NSPoint, NSProcessInfo, NSRange, NSRect,
    NSRunLoopCommonModes, NSSize, NSString, NSUInteger,
};
use objc2_quartz_core::CAFrameRateRange;
use parking_lot::Mutex;
use raw_window_handle as rwh;
use smallvec::SmallVec;
use std::{
    cell::Cell,
    ffi::{CStr, c_void},
    mem,
    ops::Range,
    path::PathBuf,
    ptr::{self, NonNull},
    rc::Rc,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use util::ResultExt;

const WINDOW_STATE_IVAR: &CStr = c"windowState";

static mut WINDOW_CLASS: *const AnyClass = ptr::null();
static mut PANEL_CLASS: *const AnyClass = ptr::null();
static mut VIEW_CLASS: *const AnyClass = ptr::null();
static mut BLURRED_VIEW_CLASS: *const AnyClass = ptr::null();
static mut IDLE_WAKE_TARGET_CLASS: *const AnyClass = ptr::null();

#[allow(non_upper_case_globals)]
const NSNormalWindowLevel: NSInteger = 0;
#[allow(non_upper_case_globals)]
const NSFloatingWindowLevel: NSInteger = 3;
#[allow(non_upper_case_globals)]
const NSPopUpWindowLevel: NSInteger = 101;
#[allow(non_upper_case_globals)]
const NSTrackingMouseEnteredAndExited: NSUInteger = 0x01;
#[allow(non_upper_case_globals)]
const NSTrackingMouseMoved: NSUInteger = 0x02;
#[allow(non_upper_case_globals)]
const NSTrackingActiveAlways: NSUInteger = 0x80;
#[allow(non_upper_case_globals)]
const NSTrackingInVisibleRect: NSUInteger = 0x200;
#[allow(non_upper_case_globals)]
const NSWindowAnimationBehaviorUtilityWindow: NSInteger = 4;
// https://developer.apple.com/documentation/appkit/nsdragoperation
type NSDragOperation = NSUInteger;
#[allow(non_upper_case_globals)]
const NSDragOperationNone: NSDragOperation = 0;
#[allow(non_upper_case_globals)]
const NSDragOperationCopy: NSDragOperation = 1;
#[derive(PartialEq)]
pub enum UserTabbingPreference {
    Never,
    Always,
    InFullScreen,
}

#[ctor]
unsafe fn build_classes() {
    unsafe {
        WINDOW_CLASS = build_window_class(c"GPUIWindow", class!(NSWindow));
        PANEL_CLASS = build_window_class(c"GPUIPanel", class!(NSPanel));
        VIEW_CLASS = {
            let mut decl = ClassBuilder::new(c"GPUIView", class!(NSView)).unwrap();
            super::accessibility::register(&mut decl);
            decl.add_ivar::<*mut c_void>(WINDOW_STATE_IVAR);
            decl.add_method(
                sel!(dealloc),
                dealloc_view as extern "C" fn(&'static mut AnyObject, Sel),
            );

            decl.add_method(
                sel!(performKeyEquivalent:),
                handle_key_equivalent as extern "C" fn(&'static AnyObject, Sel, Id) -> Bool,
            );
            decl.add_method(
                sel!(keyDown:),
                handle_key_down as extern "C" fn(&'static AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(keyUp:),
                handle_key_up as extern "C" fn(&'static AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(mouseDown:),
                handle_view_event as extern "C" fn(&'static AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(mouseUp:),
                handle_view_event as extern "C" fn(&'static AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(rightMouseDown:),
                handle_view_event as extern "C" fn(&'static AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(rightMouseUp:),
                handle_view_event as extern "C" fn(&'static AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(otherMouseDown:),
                handle_view_event as extern "C" fn(&'static AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(otherMouseUp:),
                handle_view_event as extern "C" fn(&'static AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(mouseMoved:),
                handle_view_event as extern "C" fn(&'static AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(resetCursorRects),
                reset_cursor_rects as extern "C" fn(&'static AnyObject, Sel),
            );
            decl.add_method(
                sel!(pressureChangeWithEvent:),
                handle_view_event as extern "C" fn(&'static AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(mouseExited:),
                handle_view_event as extern "C" fn(&'static AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(mouseDragged:),
                handle_view_event as extern "C" fn(&'static AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(rightMouseDragged:),
                handle_view_event as extern "C" fn(&'static AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(otherMouseDragged:),
                handle_view_event as extern "C" fn(&'static AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(scrollWheel:),
                handle_view_event as extern "C" fn(&'static AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(swipeWithEvent:),
                handle_view_event as extern "C" fn(&'static AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(magnifyWithEvent:),
                handle_view_event as extern "C" fn(&'static AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(rotateWithEvent:),
                handle_view_event as extern "C" fn(&'static AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(flagsChanged:),
                handle_view_event as extern "C" fn(&'static AnyObject, Sel, Id),
            );

            decl.add_method(
                sel!(makeBackingLayer),
                make_backing_layer as extern "C" fn(&'static AnyObject, Sel) -> Id,
            );

            decl.add_protocol(AnyProtocol::get(c"CALayerDelegate").unwrap());
            decl.add_method(
                sel!(viewDidChangeBackingProperties),
                view_did_change_backing_properties as extern "C" fn(&'static AnyObject, Sel),
            );
            decl.add_method(
                sel!(setFrameSize:),
                set_frame_size as extern "C" fn(&'static AnyObject, Sel, NSSize),
            );
            decl.add_method(
                sel!(displayLayer:),
                display_layer as extern "C" fn(&'static AnyObject, Sel, Id),
            );

            decl.add_protocol(AnyProtocol::get(c"NSTextInputClient").unwrap());
            decl.add_method(
                sel!(validAttributesForMarkedText),
                valid_attributes_for_marked_text as extern "C" fn(&'static AnyObject, Sel) -> Id,
            );
            decl.add_method(
                sel!(hasMarkedText),
                has_marked_text as extern "C" fn(&'static AnyObject, Sel) -> Bool,
            );
            decl.add_method(
                sel!(markedRange),
                marked_range as extern "C" fn(&'static AnyObject, Sel) -> NSRange,
            );
            decl.add_method(
                sel!(selectedRange),
                selected_range as extern "C" fn(&'static AnyObject, Sel) -> NSRange,
            );
            decl.add_method(
                sel!(firstRectForCharacterRange:actualRange:),
                first_rect_for_character_range
                    as extern "C" fn(&'static AnyObject, Sel, NSRange, Id) -> NSRect,
            );
            decl.add_method(
                sel!(insertText:replacementRange:),
                insert_text as extern "C" fn(&'static AnyObject, Sel, Id, NSRange),
            );
            decl.add_method(
                sel!(setMarkedText:selectedRange:replacementRange:),
                set_marked_text as extern "C" fn(&'static AnyObject, Sel, Id, NSRange, NSRange),
            );
            decl.add_method(
                sel!(unmarkText),
                unmark_text as extern "C" fn(&'static AnyObject, Sel),
            );
            decl.add_method(
                sel!(attributedSubstringForProposedRange:actualRange:),
                attributed_substring_for_proposed_range
                    as extern "C" fn(&'static AnyObject, Sel, NSRange, *mut c_void) -> Id,
            );
            decl.add_method(
                sel!(viewDidChangeEffectiveAppearance),
                view_did_change_effective_appearance as extern "C" fn(&'static AnyObject, Sel),
            );

            // Suppress beep on keystrokes with modifier keys.
            decl.add_method(
                sel!(doCommandBySelector:),
                do_command_by_selector as extern "C" fn(&'static AnyObject, Sel, Sel),
            );

            decl.add_method(
                sel!(acceptsFirstMouse:),
                accepts_first_mouse as extern "C" fn(&'static AnyObject, Sel, Id) -> Bool,
            );
            decl.add_method(
                sel!(_opaqueRectForWindowMoveWhenInTitlebar),
                opaque_rect_for_window_move_when_in_titlebar
                    as extern "C" fn(&'static AnyObject, Sel) -> NSRect,
            );

            decl.add_method(
                sel!(characterIndexForPoint:),
                character_index_for_point
                    as extern "C" fn(&'static AnyObject, Sel, NSPoint) -> NSUInteger,
            );
            decl.register()
        };
        BLURRED_VIEW_CLASS = {
            let mut decl = ClassBuilder::new(c"BlurredView", class!(NSVisualEffectView)).unwrap();
            decl.add_method(
                sel!(initWithFrame:),
                blurred_view_init_with_frame
                    as extern "C" fn(&'static AnyObject, Sel, NSRect) -> Id,
            );
            decl.add_method(
                sel!(updateLayer),
                blurred_view_update_layer as extern "C" fn(&'static AnyObject, Sel),
            );
            decl.register()
        };
        IDLE_WAKE_TARGET_CLASS = {
            let mut decl = ClassBuilder::new(c"GPUIIdleWakeTarget", class!(NSObject)).unwrap();
            decl.add_method(
                sel!(idleWakeTick:),
                idle_wake_tick as extern "C" fn(&'static AnyObject, Sel, Id),
            );
            decl.register()
        };
    }
}

/// `GPUI_IDLE_WAKE=link`: `NSView.displayLink` (macOS 14+) с `preferredFrameRateRange` 120 Гц.
///
/// Кадры по-прежнему задаёт CVDisplayLink, о котором WindowServer не знает. Этот DisplayLink
/// ничего не рисует: пока он не на паузе, система видит запрос высокой частоты и, по замыслу
/// опыта, не опускает частоту дисплея в покое после ввода.
struct IdleWakeLink {
    link: Id,
    paused: bool,
    deadline: Option<std::time::Instant>,
}

impl IdleWakeLink {
    unsafe fn new(native_view: Id) -> Option<Self> {
        unsafe {
            let supported: bool =
                msg_send![native_view, respondsToSelector: sel!(displayLinkWithTarget:selector:)];
            if !supported {
                log::warn!("idle wake: NSView.displayLink requires macOS 14");
                return None;
            }
            let target: Id = msg_send![IDLE_WAKE_TARGET_CLASS, new];
            // CADisplayLink удерживает цель до invalidate, своя ссылка на неё не нужна.
            let link: Id = msg_send![
                native_view,
                displayLinkWithTarget: target,
                selector: sel!(idleWakeTick:)
            ];
            let _: () = msg_send![target, release];
            if link == NIL {
                log::error!("idle wake: NSView.displayLink returned nil");
                return None;
            }
            let link: Id = msg_send![link, retain];
            let range = CAFrameRateRange {
                minimum: 120.,
                maximum: 120.,
                preferred: 120.,
            };
            let _: () = msg_send![link, setPreferredFrameRateRange: range];
            let _: () = msg_send![link, setPaused: Bool::YES];
            let run_loop: Id = msg_send![class!(NSRunLoop), mainRunLoop];
            let _: () = msg_send![link, addToRunLoop: run_loop, forMode: NSRunLoopCommonModes];
            Some(Self {
                link,
                paused: true,
                deadline: None,
            })
        }
    }

    fn arm(&mut self, now: std::time::Instant, hold: Duration) {
        self.deadline = Some(now + hold);
        if self.paused {
            unsafe {
                let _: () = msg_send![self.link, setPaused: Bool::NO];
            }
            self.paused = false;
        }
    }

    fn expire(&mut self, now: std::time::Instant) {
        if !self.paused && self.deadline.is_none_or(|deadline| now >= deadline) {
            self.pause();
        }
    }

    fn pause(&mut self) {
        if !self.paused {
            unsafe {
                let _: () = msg_send![self.link, setPaused: Bool::YES];
            }
            self.paused = true;
        }
    }
}

impl Drop for IdleWakeLink {
    fn drop(&mut self) {
        unsafe {
            let _: () = msg_send![self.link, invalidate];
            let _: () = msg_send![self.link, release];
        }
    }
}

extern "C" fn idle_wake_tick(_: &AnyObject, _: Sel, _: Id) {}

pub(crate) fn convert_mouse_position(position: NSPoint, window_height: Pixels) -> Point<Pixels> {
    point(
        px(position.x as f32),
        // macOS screen coordinates are relative to bottom left
        window_height - px(position.y as f32),
    )
}

unsafe fn build_window_class(name: &'static CStr, superclass: &AnyClass) -> *const AnyClass {
    unsafe {
        let mut decl = ClassBuilder::new(name, superclass).unwrap();
        decl.add_ivar::<*mut c_void>(WINDOW_STATE_IVAR);
        decl.add_method(
            sel!(dealloc),
            dealloc_window as extern "C" fn(&'static AnyObject, Sel),
        );

        decl.add_method(
            sel!(canBecomeMainWindow),
            yes as extern "C" fn(&'static AnyObject, Sel) -> Bool,
        );
        decl.add_method(
            sel!(canBecomeKeyWindow),
            yes as extern "C" fn(&'static AnyObject, Sel) -> Bool,
        );
        decl.add_method(
            sel!(windowDidResize:),
            window_did_resize as extern "C" fn(&'static AnyObject, Sel, Id),
        );
        decl.add_method(
            sel!(windowWillStartLiveResize:),
            window_will_start_live_resize as extern "C" fn(&'static AnyObject, Sel, Id),
        );
        decl.add_method(
            sel!(windowDidEndLiveResize:),
            window_did_end_live_resize as extern "C" fn(&'static AnyObject, Sel, Id),
        );
        decl.add_method(
            sel!(windowDidChangeOcclusionState:),
            window_did_change_occlusion_state as extern "C" fn(&'static AnyObject, Sel, Id),
        );
        decl.add_method(
            sel!(windowWillEnterFullScreen:),
            window_will_enter_fullscreen as extern "C" fn(&'static AnyObject, Sel, Id),
        );
        decl.add_method(
            sel!(windowWillExitFullScreen:),
            window_will_exit_fullscreen as extern "C" fn(&'static AnyObject, Sel, Id),
        );
        decl.add_method(
            sel!(windowDidExitFullScreen:),
            window_did_exit_fullscreen as extern "C" fn(&'static AnyObject, Sel, Id),
        );
        decl.add_method(
            sel!(windowDidMove:),
            window_did_move as extern "C" fn(&'static AnyObject, Sel, Id),
        );
        decl.add_method(
            sel!(windowDidChangeScreen:),
            window_did_change_screen as extern "C" fn(&'static AnyObject, Sel, Id),
        );
        decl.add_method(
            sel!(windowDidBecomeKey:),
            window_did_change_key_status as extern "C" fn(&'static AnyObject, Sel, Id),
        );
        decl.add_method(
            sel!(windowDidResignKey:),
            window_did_change_key_status as extern "C" fn(&'static AnyObject, Sel, Id),
        );
        decl.add_method(
            sel!(windowShouldClose:),
            window_should_close as extern "C" fn(&'static AnyObject, Sel, Id) -> Bool,
        );

        decl.add_method(
            sel!(close),
            close_window as extern "C" fn(&'static AnyObject, Sel),
        );

        decl.add_method(
            sel!(draggingEntered:),
            dragging_entered as extern "C" fn(&'static AnyObject, Sel, Id) -> NSDragOperation,
        );
        decl.add_method(
            sel!(draggingUpdated:),
            dragging_updated as extern "C" fn(&'static AnyObject, Sel, Id) -> NSDragOperation,
        );
        decl.add_method(
            sel!(draggingExited:),
            dragging_exited as extern "C" fn(&'static AnyObject, Sel, Id),
        );
        decl.add_method(
            sel!(performDragOperation:),
            perform_drag_operation as extern "C" fn(&'static AnyObject, Sel, Id) -> Bool,
        );
        decl.add_method(
            sel!(concludeDragOperation:),
            conclude_drag_operation as extern "C" fn(&'static AnyObject, Sel, Id),
        );
        decl.add_method(
            sel!(draggingEnded:),
            dragging_exited as extern "C" fn(&'static AnyObject, Sel, Id),
        );

        decl.add_method(
            sel!(addTitlebarAccessoryViewController:),
            add_titlebar_accessory_view_controller as extern "C" fn(&'static AnyObject, Sel, Id),
        );

        decl.add_method(
            sel!(moveTabToNewWindow:),
            move_tab_to_new_window as extern "C" fn(&'static AnyObject, Sel, Id),
        );

        decl.add_method(
            sel!(mergeAllWindows:),
            merge_all_windows as extern "C" fn(&'static AnyObject, Sel, Id),
        );

        decl.add_method(
            sel!(selectNextTab:),
            select_next_tab as extern "C" fn(&'static AnyObject, Sel, Id),
        );

        decl.add_method(
            sel!(selectPreviousTab:),
            select_previous_tab as extern "C" fn(&'static AnyObject, Sel, Id),
        );

        decl.add_method(
            sel!(toggleTabBar:),
            toggle_tab_bar as extern "C" fn(&'static AnyObject, Sel, Id),
        );

        decl.register()
    }
}

struct TrafficLightFrames {
    titlebar: NSRect,
    close: NSRect,
    minimize: NSRect,
    zoom: NSRect,
}

struct TrafficLightButtons {
    close: Retained<NSButton>,
    minimize: Retained<NSButton>,
    zoom: Retained<NSButton>,
}

struct SimpleFullscreenState {
    frame: NSRect,
    bounds: Bounds<Pixels>,
    style_mask: NSWindowStyleMask,
}

enum SimpleFullscreenPlan {
    Enter { screen_frame: NSRect },
    Exit(SimpleFullscreenState),
}

struct SimpleFullscreenAppState {
    window_count: usize,
    saved_presentation_options: NSApplicationPresentationOptions,
}

static SIMPLE_FULLSCREEN_APP_STATE: Mutex<Option<SimpleFullscreenAppState>> = Mutex::new(None);

unsafe fn push_simple_fullscreen_presentation_options() {
    let mut app_state = SIMPLE_FULLSCREEN_APP_STATE.lock();
    match app_state.as_mut() {
        Some(app_state) => app_state.window_count += 1,
        None => unsafe {
            let app: Id = msg_send![class!(NSApplication), sharedApplication];
            let saved_presentation_options: NSApplicationPresentationOptions =
                msg_send![app, presentationOptions];
            let options = NSApplicationPresentationOptions::AutoHideDock
                | NSApplicationPresentationOptions::AutoHideMenuBar;
            let _: () = msg_send![app, setPresentationOptions: options];
            *app_state = Some(SimpleFullscreenAppState {
                window_count: 1,
                saved_presentation_options,
            });
        },
    }
}

unsafe fn pop_simple_fullscreen_presentation_options() {
    let mut app_state = SIMPLE_FULLSCREEN_APP_STATE.lock();
    if let Some(state) = app_state.as_mut() {
        state.window_count = state.window_count.saturating_sub(1);
        if state.window_count == 0 {
            unsafe {
                let app: Id = msg_send![class!(NSApplication), sharedApplication];
                let _: () =
                    msg_send![app, setPresentationOptions: state.saved_presentation_options];
            }
            *app_state = None;
        }
    }
}

unsafe fn apply_simple_fullscreen_plan(
    native_window: Id,
    native_view: Id,
    plan: SimpleFullscreenPlan,
) {
    unsafe {
        match plan {
            SimpleFullscreenPlan::Exit(saved) => {
                pop_simple_fullscreen_presentation_options();
                let _: () = msg_send![native_window, setStyleMask: saved.style_mask];
                let _: () = msg_send![native_window, setFrame: saved.frame, display: Bool::YES];
            }
            SimpleFullscreenPlan::Enter { screen_frame } => {
                push_simple_fullscreen_presentation_options();
                let _: () = msg_send![native_window, setStyleMask: NSWindowStyleMask::Borderless];
                let _: () = msg_send![native_window, setFrame: screen_frame, display: Bool::YES];
            }
        }
        // Смена `styleMask` сбрасывает key window и first responder в AppKit.
        let _: () = msg_send![native_window, makeKeyAndOrderFront: NIL];
        let _: bool = msg_send![native_window, makeFirstResponder: native_view];
    }
}

fn directional_resize_spec(
    style: CursorStyle,
) -> Option<(NSCursorFrameResizePosition, NSCursorFrameResizeDirections)> {
    match style {
        CursorStyle::ResizeUpLeft => Some((
            NSCursorFrameResizePosition::TopLeft,
            NSCursorFrameResizeDirections::Outward,
        )),
        CursorStyle::ResizeUpRight => Some((
            NSCursorFrameResizePosition::TopRight,
            NSCursorFrameResizeDirections::Outward,
        )),
        CursorStyle::ResizeDownLeft => Some((
            NSCursorFrameResizePosition::BottomLeft,
            NSCursorFrameResizeDirections::Outward,
        )),
        CursorStyle::ResizeDownRight => Some((
            NSCursorFrameResizePosition::BottomRight,
            NSCursorFrameResizeDirections::Outward,
        )),
        CursorStyle::ResizeUpLeftDownRight => Some((
            NSCursorFrameResizePosition::TopLeft,
            NSCursorFrameResizeDirections::All,
        )),
        CursorStyle::ResizeUpRightDownLeft => Some((
            NSCursorFrameResizePosition::TopRight,
            NSCursorFrameResizeDirections::All,
        )),
        _ => None,
    }
}

unsafe fn directional_resize_cursor(
    position: NSCursorFrameResizePosition,
    directions: NSCursorFrameResizeDirections,
) -> Id {
    let responds: Bool = unsafe {
        msg_send![
            class!(NSCursor),
            respondsToSelector: sel!(frameResizeCursorFromPosition:inDirections:)
        ]
    };
    if responds.as_bool() {
        unsafe {
            msg_send![
                class!(NSCursor),
                frameResizeCursorFromPosition: position,
                inDirections: directions
            ]
        }
    } else {
        let nw_se = matches!(
            position,
            NSCursorFrameResizePosition::TopLeft | NSCursorFrameResizePosition::BottomRight
        );
        if nw_se {
            unsafe { msg_send![class!(NSCursor), _windowResizeNorthWestSouthEastCursor] }
        } else {
            unsafe { msg_send![class!(NSCursor), _windowResizeNorthEastSouthWestCursor] }
        }
    }
}

pub(super) unsafe fn ns_cursor_for_style(style: CursorStyle) -> Id {
    if let Some((position, directions)) = directional_resize_spec(style) {
        return unsafe { directional_resize_cursor(position, directions) };
    }
    unsafe {
        match style {
            CursorStyle::Arrow => msg_send![class!(NSCursor), arrowCursor],
            CursorStyle::IBeam => msg_send![class!(NSCursor), IBeamCursor],
            CursorStyle::Crosshair => msg_send![class!(NSCursor), crosshairCursor],
            CursorStyle::ClosedHand => msg_send![class!(NSCursor), closedHandCursor],
            CursorStyle::OpenHand => msg_send![class!(NSCursor), openHandCursor],
            CursorStyle::PointingHand => msg_send![class!(NSCursor), pointingHandCursor],
            CursorStyle::ResizeLeftRight => msg_send![class!(NSCursor), resizeLeftRightCursor],
            CursorStyle::ResizeUpDown => msg_send![class!(NSCursor), resizeUpDownCursor],
            CursorStyle::ResizeLeft => msg_send![class!(NSCursor), resizeLeftCursor],
            CursorStyle::ResizeRight => msg_send![class!(NSCursor), resizeRightCursor],
            CursorStyle::ResizeColumn => msg_send![class!(NSCursor), resizeLeftRightCursor],
            CursorStyle::ResizeRow => msg_send![class!(NSCursor), resizeUpDownCursor],
            CursorStyle::ResizeUp => msg_send![class!(NSCursor), resizeUpCursor],
            CursorStyle::ResizeDown => msg_send![class!(NSCursor), resizeDownCursor],
            CursorStyle::IBeamCursorForVerticalLayout => {
                msg_send![class!(NSCursor), IBeamCursorForVerticalLayout]
            }
            CursorStyle::OperationNotAllowed => {
                msg_send![class!(NSCursor), operationNotAllowedCursor]
            }
            CursorStyle::DragLink => msg_send![class!(NSCursor), dragLinkCursor],
            CursorStyle::DragCopy => msg_send![class!(NSCursor), dragCopyCursor],
            CursorStyle::ContextualMenu => msg_send![class!(NSCursor), contextualMenuCursor],
            CursorStyle::ResizeUpLeft
            | CursorStyle::ResizeUpRight
            | CursorStyle::ResizeDownLeft
            | CursorStyle::ResizeDownRight
            | CursorStyle::ResizeUpLeftDownRight
            | CursorStyle::ResizeUpRightDownLeft => unreachable!(),
            CursorStyle::None => NIL,
        }
    }
}

unsafe fn is_gpui_window(window: Id) -> bool {
    unsafe {
        let is_window: bool = msg_send![window, isKindOfClass: WINDOW_CLASS];
        let is_panel: bool = msg_send![window, isKindOfClass: PANEL_CLASS];
        is_window || is_panel
    }
}

pub(super) unsafe fn set_active_window_cursor_style(style: CursorStyle) {
    unsafe {
        let app: Id = msg_send![class!(NSApplication), sharedApplication];
        let key_window: Id = msg_send![app, keyWindow];
        let main_window: Id = msg_send![app, mainWindow];
        let active_window = if !key_window.is_null() && is_gpui_window(key_window) {
            Some(key_window)
        } else if !main_window.is_null() && is_gpui_window(main_window) {
            Some(main_window)
        } else {
            None
        };

        let Some(active_window) = active_window else {
            return;
        };

        let window_state = get_window_state(&*active_window);
        let mut window_state = window_state.lock();
        if window_state.cursor_style != style {
            window_state.cursor_style = style;
            let _: () = msg_send![
                window_state.native_window,
                invalidateCursorRectsForView: window_state.native_view.as_ptr()
            ];
        }
    }
}

extern "C" fn reset_cursor_rects(this: &AnyObject, _: Sel) {
    unsafe {
        let _: () = msg_send![super(this, class!(NSView)), resetCursorRects];
        let window_state = get_window_state(this);
        let cursor_style = window_state.lock().cursor_style;
        if cursor_style == CursorStyle::None {
            return;
        }
        let cursor = ns_cursor_for_style(cursor_style);
        if cursor != NIL {
            let bounds: NSRect = msg_send![this, bounds];
            let _: () = msg_send![this, addCursorRect: bounds, cursor: cursor];
        }
    }
}

struct MacWindowState {
    handle: AnyWindowHandle,
    executor: ForegroundExecutor,
    native_window: Id,
    native_view: NonNull<AnyObject>,
    accessibility: std::rc::Weak<MacAccessibility>,
    blurred_view: Option<Id>,
    frame_source: Option<WindowFrameSource>,
    idle_wake_link: Option<IdleWakeLink>,
    idle_wake_link_unavailable: bool,
    renderer: renderer::Renderer,
    request_frame_callback: Option<Box<dyn FnMut(RequestFrameOptions)>>,
    event_callback: Option<Box<dyn FnMut(PlatformInput) -> crate::DispatchEventResult>>,
    activate_callback: Option<Box<dyn FnMut(bool)>>,
    resize_callback: Option<Box<dyn FnMut(Size<Pixels>, f32)>>,
    moved_callback: Option<Box<dyn FnMut()>>,
    should_close_callback: Option<Box<dyn FnMut() -> bool>>,
    close_callback: Option<Box<dyn FnOnce()>>,
    appearance_changed_callback: Option<Box<dyn FnMut()>>,
    input_handler: Option<PlatformInputHandler>,
    last_key_equivalent: Option<KeyDownEvent>,
    synthetic_drag_counter: usize,
    traffic_light_position: Option<Point<Pixels>>,
    traffic_light_frames: Option<TrafficLightFrames>,
    transparent_titlebar: bool,
    previous_modifiers_changed_event: Option<PlatformInput>,
    keystroke_for_do_command: Option<Keystroke>,
    do_command_handled: Option<bool>,
    external_files_dragged: bool,
    // Whether the next left-mouse click is also the focusing click.
    first_mouse: bool,
    app_owns_titlebar_drag: bool,
    fullscreen_restore_bounds: Bounds<Pixels>,
    simple_fullscreen_state: Option<SimpleFullscreenState>,
    cursor_style: CursorStyle,
    cursor_visible: Arc<AtomicBool>,
    sheet_parent: Option<Id>,
    move_tab_to_new_window_callback: Option<Box<dyn FnMut()>>,
    merge_all_windows_callback: Option<Box<dyn FnMut()>>,
    select_next_tab_callback: Option<Box<dyn FnMut()>>,
    select_previous_tab_callback: Option<Box<dyn FnMut()>>,
    toggle_tab_bar_callback: Option<Box<dyn FnMut()>>,
    activated_least_once: bool,
    /// Окно было открыто видимым (`show == true`), но AppKit ещё не доставил первое
    /// `windowDidChangeOcclusionState:`. До этого события `occlusionState` ещё не содержит
    /// `Visible`, хотя окно уже показано и должно сразу запускать `CVDisplayLink`.
    awaiting_initial_occlusion: bool,
    missed_display_layer: bool,
    /// Идёт интерактивное изменение размера окна мышью (`windowWillStartLiveResize:`..
    /// `windowDidEndLiveResize:`): DisplayLink остановлен один раз на всё перетаскивание,
    /// а кадры синхронно коммитятся в `CATransaction` через `display_layer`.
    in_live_resize: bool,
    /// `displayLayer:` пришёл вне live resize при работающем DisplayLink: переносим
    /// гарантированный показ на ближайший такт `step()` без срыва 120 Гц.
    display_layer_requested_present: bool,
    /// Последний запрошенный программный размер окна, ожидающий применения на главном потоке.
    pending_resize: Option<Size<Pixels>>,
    closed: Arc<AtomicBool>,
    /// Такт DisplayLink, переданный последнему запросу кадра из `step`. Повтор показа,
    /// отложенного из-за неготового drawable, относится к этому же такту.
    #[cfg(feature = "frame-trace")]
    last_requested_trace_display_tick: Option<crate::frame_trace::FrameTraceDisplayTick>,
    /// Такт пропущен без построения кадра: drawable корневого слоя не был готов. Кадр строит
    /// `step` по сигналу готовности.
    #[cfg(not(feature = "macos-blade"))]
    frame_waits_for_drawable: bool,
    #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
    testing_scale_override: Option<f32>,
    #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
    testing_appearance_override: Option<WindowAppearance>,
    #[cfg(feature = "testing-hooks")]
    testing_viewport_size_override: Option<Size<Pixels>>,
}

impl MacWindowState {
    fn move_traffic_light(&mut self) {
        if let Some(traffic_light_position) = self.traffic_light_position {
            if self.is_fullscreen() {
                self.restore_traffic_light();
                return;
            }

            if self.traffic_light_frames.is_none() {
                self.traffic_light_frames = self.capture_traffic_light_frames();
            }

            let window_height = Pixels::from(self.native_window().frame().size.height);
            if self.traffic_light_frames.is_some() {
                // AppKit может пересоздавать стандартные кнопки заголовка,
                // поэтому запрашиваем живые view при каждой перестановке.
                let Some(buttons) = self.traffic_light_buttons() else {
                    return;
                };
                let Some(titlebar_container) = Self::titlebar_container(&buttons.close) else {
                    return;
                };

                let close_frame = buttons.close.frame();
                let minimize_frame = buttons.minimize.frame();
                let button_width = Pixels::from(close_frame.size.width);
                let button_height = Pixels::from(close_frame.size.height);
                let button_padding = Pixels::from(
                    minimize_frame.origin.x - close_frame.origin.x - close_frame.size.width,
                );
                let container_height =
                    button_height + traffic_light_position.y + traffic_light_position.y;

                let mut titlebar_frame = titlebar_container.frame();
                titlebar_frame.size.height = container_height.to_f64();
                titlebar_frame.origin.y = (window_height - container_height).to_f64();

                let minimize_x = traffic_light_position.x + button_width + button_padding;
                let zoom_x = minimize_x + button_width + button_padding;

                titlebar_container.setFrame(titlebar_frame);
                buttons.close.setFrameOrigin(NSPoint::new(
                    traffic_light_position.x.to_f64(),
                    traffic_light_position.y.to_f64(),
                ));
                buttons.minimize.setFrameOrigin(NSPoint::new(
                    minimize_x.to_f64(),
                    traffic_light_position.y.to_f64(),
                ));
                buttons.zoom.setFrameOrigin(NSPoint::new(
                    zoom_x.to_f64(),
                    traffic_light_position.y.to_f64(),
                ));

                titlebar_container.updateTrackingAreas();
                buttons.close.updateTrackingAreas();
                buttons.minimize.updateTrackingAreas();
                buttons.zoom.updateTrackingAreas();
            }
        }
    }

    fn capture_traffic_light_frames(&self) -> Option<TrafficLightFrames> {
        let buttons = self.traffic_light_buttons()?;
        let titlebar_container = Self::titlebar_container(&buttons.close)?;

        Some(TrafficLightFrames {
            titlebar: titlebar_container.frame(),
            close: buttons.close.frame(),
            minimize: buttons.minimize.frame(),
            zoom: buttons.zoom.frame(),
        })
    }

    fn native_window(&self) -> &NSWindow {
        // SAFETY: `MacWindow::open` инициализирует `self.native_window` экземпляром
        // `GPUIWindow` (`NSWindow`) или `GPUIPanel` (`NSPanel`, наследник `NSWindow`).
        unsafe { &*self.native_window.cast::<NSWindow>() }
    }

    fn traffic_light_buttons(&self) -> Option<TrafficLightButtons> {
        let window = self.native_window();
        Some(TrafficLightButtons {
            close: window.standardWindowButton(NSWindowButton::CloseButton)?,
            minimize: window.standardWindowButton(NSWindowButton::MiniaturizeButton)?,
            zoom: window.standardWindowButton(NSWindowButton::ZoomButton)?,
        })
    }

    fn titlebar_container(close_button: &NSButton) -> Option<Retained<NSView>> {
        // SAFETY: `close_button` получен от `standardWindowButton(_:)`; `superview()`
        // возвращает удержанный `Option<Retained<NSView>>`.
        unsafe {
            let button_container = close_button.superview()?;
            button_container.superview()
        }
    }

    fn restore_traffic_light(&mut self) {
        if let Some(frames) = self.traffic_light_frames.take() {
            let Some(buttons) = self.traffic_light_buttons() else {
                return;
            };
            let Some(titlebar_container) = Self::titlebar_container(&buttons.close) else {
                return;
            };

            buttons.close.setFrame(frames.close);
            buttons.minimize.setFrame(frames.minimize);
            buttons.zoom.setFrame(frames.zoom);
            titlebar_container.setFrame(frames.titlebar);

            titlebar_container.updateTrackingAreas();
            buttons.close.updateTrackingAreas();
            buttons.minimize.updateTrackingAreas();
            buttons.zoom.updateTrackingAreas();
        }
    }

    fn has_multiple_native_tabs(&self) -> bool {
        unsafe {
            let windows: Id = msg_send![self.native_window, tabbedWindows];
            if windows.is_null() {
                return false;
            }
            let count: NSUInteger = msg_send![windows, count];
            count > 1
        }
    }

    fn start_display_link(&mut self) {
        let closed = self.closed.load(Ordering::Acquire);
        let (occlusion_visible, window_visible, window_miniaturized) = unsafe {
            let occlusion_state: NSWindowOcclusionState =
                msg_send![self.native_window, occlusionState];
            let visible: bool = msg_send![self.native_window, isVisible];
            let miniaturized: bool = msg_send![self.native_window, isMiniaturized];
            (
                occlusion_state.contains(NSWindowOcclusionState::Visible),
                visible,
                miniaturized,
            )
        };
        if !should_start_display_link(
            closed,
            self.in_live_resize,
            occlusion_visible,
            self.awaiting_initial_occlusion,
            window_visible,
            window_miniaturized,
        ) {
            self.stop_display_link();
            return;
        }
        let Some(display_id) = (unsafe {
            let screen: Id = msg_send![self.native_window, screen];
            display_id_for_screen(screen)
        }) else {
            // AppKit может временно вернуть nil во время переконфигурации мониторов.
            self.stop_display_link();
            return;
        };
        let data = self.native_view.as_ptr() as *mut c_void;
        self.frame_source
            .get_or_insert_with(|| WindowFrameSource::new(data, step))
            .start(display_id)
            .log_err();
    }

    fn stop_display_link(&mut self) {
        if let Some(frame_source) = self.frame_source.as_mut() {
            frame_source.stop();
        }
        if let Some(idle_wake_link) = self.idle_wake_link.as_mut() {
            idle_wake_link.pause();
        }
    }

    /// Ввод: просить высокую частоту дисплея ещё `hold` (только `GPUI_IDLE_WAKE=link`).
    fn arm_idle_wake(&mut self) {
        let config = crate::idle_wake::IdleWakeConfig::global();
        if !config.link || self.idle_wake_link_unavailable {
            return;
        }
        if self.idle_wake_link.is_none() {
            // Лениво: к первому вводу вид уже в окне, а без режима объект не создаётся вовсе.
            self.idle_wake_link = unsafe { IdleWakeLink::new(self.native_view.as_ptr()) };
            self.idle_wake_link_unavailable = self.idle_wake_link.is_none();
        }
        if let Some(idle_wake_link) = self.idle_wake_link.as_mut() {
            idle_wake_link.arm(std::time::Instant::now(), config.hold);
        }
    }

    fn is_maximized(&self) -> bool {
        unsafe {
            let bounds = self.bounds();
            let screen: Id = msg_send![self.native_window, screen];
            let visible_frame: NSRect = msg_send![screen, visibleFrame];
            let screen_size: Size<Pixels> = visible_frame.into();
            bounds.size == screen_size
        }
    }

    fn is_fullscreen(&self) -> bool {
        unsafe {
            let style_mask: NSWindowStyleMask = msg_send![self.native_window, styleMask];
            style_mask.contains(NSWindowStyleMask::FullScreen)
        }
    }

    fn toggle_simple_fullscreen(&mut self) -> Option<SimpleFullscreenPlan> {
        if self.is_fullscreen() {
            return None;
        }
        if let Some(saved) = self.simple_fullscreen_state.take() {
            Some(SimpleFullscreenPlan::Exit(saved))
        } else {
            let screen: Id = unsafe { msg_send![self.native_window, screen] };
            if screen == NIL {
                return None;
            }
            let screen_frame: NSRect = unsafe { msg_send![screen, frame] };
            let bounds = self.bounds();
            self.simple_fullscreen_state = Some(SimpleFullscreenState {
                frame: unsafe { msg_send![self.native_window, frame] },
                bounds,
                style_mask: unsafe { msg_send![self.native_window, styleMask] },
            });
            Some(SimpleFullscreenPlan::Enter { screen_frame })
        }
    }

    fn bounds(&self) -> Bounds<Pixels> {
        let mut window_frame: NSRect = unsafe { msg_send![self.native_window, frame] };
        let screen: Id = unsafe { msg_send![self.native_window, screen] };
        if screen == NIL {
            return Bounds::new(point(px(0.), px(0.)), crate::DEFAULT_WINDOW_SIZE);
        }
        let screen_frame: NSRect = unsafe { msg_send![screen, frame] };

        // Flip the y coordinate to be top-left origin
        window_frame.origin.y =
            screen_frame.size.height - window_frame.origin.y - window_frame.size.height;

        let bounds = Bounds::new(
            point(
                px((window_frame.origin.x - screen_frame.origin.x) as f32),
                px((window_frame.origin.y + screen_frame.origin.y) as f32),
            ),
            size(
                px(window_frame.size.width as f32),
                px(window_frame.size.height as f32),
            ),
        );
        #[cfg(feature = "testing-hooks")]
        if let Some(override_size) = self.testing_viewport_size_override {
            return Bounds::new(bounds.origin, override_size);
        }
        bounds
    }

    fn content_size(&self) -> Size<Pixels> {
        #[cfg(feature = "testing-hooks")]
        if let Some(override_size) = self.testing_viewport_size_override {
            return override_size;
        }
        let frame: NSRect = unsafe {
            let content_view: Id = msg_send![self.native_window, contentView];
            msg_send![content_view, frame]
        };
        let NSSize { width, height } = frame.size;
        size(px(width as f32), px(height as f32))
    }

    fn scale_factor(&self) -> f32 {
        #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
        if let Some(override_scale) = self.testing_scale_override {
            return override_scale;
        }
        get_scale_factor(self.native_window)
    }

    fn window_bounds(&self) -> WindowBounds {
        if let Some(simple_fullscreen) = &self.simple_fullscreen_state {
            WindowBounds::Fullscreen(simple_fullscreen.bounds)
        } else if self.is_fullscreen() {
            WindowBounds::Fullscreen(self.fullscreen_restore_bounds)
        } else {
            WindowBounds::Windowed(self.bounds())
        }
    }
}

unsafe impl Send for MacWindowState {}

pub(crate) struct MacWindow(Arc<Mutex<MacWindowState>>, Rc<MacAccessibility>);

impl MacWindow {
    pub fn open(
        handle: AnyWindowHandle,
        WindowParams {
            bounds,
            titlebar,
            kind,
            is_movable,
            app_owns_titlebar_drag,
            is_resizable,
            is_minimizable,
            focus,
            show,
            display_id,
            window_min_size,
            tabbing_identifier,
        }: WindowParams,
        executor: ForegroundExecutor,
        renderer_context: renderer::Context,
        cursor_visible: Arc<AtomicBool>,
    ) -> Self {
        autoreleasepool(|_| unsafe {
            let allows_automatic_window_tabbing = tabbing_identifier.is_some();
            let _: () = msg_send![
                class!(NSWindow),
                setAllowsAutomaticWindowTabbing: allows_automatic_window_tabbing.to_objc()
            ];

            let mut style_mask;
            if let Some(titlebar) = titlebar.as_ref() {
                style_mask = NSWindowStyleMask::Closable | NSWindowStyleMask::Titled;

                if is_resizable {
                    style_mask |= NSWindowStyleMask::Resizable;
                }

                if is_minimizable {
                    style_mask |= NSWindowStyleMask::Miniaturizable;
                }

                if titlebar.appears_transparent {
                    style_mask |= NSWindowStyleMask::FullSizeContentView;
                }
            } else {
                style_mask = NSWindowStyleMask::Titled | NSWindowStyleMask::FullSizeContentView;
            }

            let native_window: Id = match kind {
                WindowKind::Normal => msg_send![WINDOW_CLASS, alloc],
                WindowKind::PopUp => {
                    style_mask |= NSWindowStyleMask::NonactivatingPanel;
                    msg_send![PANEL_CLASS, alloc]
                }
                WindowKind::Floating | WindowKind::Dialog => msg_send![PANEL_CLASS, alloc],
            };

            let display = display_id
                .and_then(MacDisplay::find_by_id)
                .unwrap_or_else(MacDisplay::primary);

            let mut target_screen = NIL;
            let mut screen_frame = None;

            let screens: Id = msg_send![class!(NSScreen), screens];
            let count: NSUInteger = msg_send![screens, count];
            for i in 0..count {
                let screen: Id = msg_send![screens, objectAtIndex: i];
                let frame: NSRect = msg_send![screen, frame];
                if display_id_for_screen(screen) == Some(display.0) {
                    screen_frame = Some(frame);
                    target_screen = screen;
                }
            }

            let screen_frame = screen_frame.unwrap_or_else(|| {
                let screen: Id = msg_send![class!(NSScreen), mainScreen];
                target_screen = screen;
                msg_send![screen, frame]
            });

            let window_rect = NSRect::new(
                NSPoint::new(
                    screen_frame.origin.x + bounds.origin.x.0 as f64,
                    screen_frame.origin.y
                        + (display.bounds().size.height - bounds.origin.y).0 as f64,
                ),
                NSSize::new(bounds.size.width.0 as f64, bounds.size.height.0 as f64),
            );

            let native_window: Id = msg_send![
                native_window,
                initWithContentRect: window_rect,
                styleMask: style_mask,
                backing: NSBackingStoreType::Buffered,
                defer: Bool::NO,
                screen: target_screen
            ];
            assert!(!native_window.is_null());
            #[allow(deprecated)]
            let dragged_types: Id =
                msg_send![class!(NSArray), arrayWithObject: NSFilenamesPboardType];
            let _: () = msg_send![native_window, registerForDraggedTypes: dragged_types];
            let _: () = msg_send![native_window, setReleasedWhenClosed: Bool::NO];

            let content_view: Id = msg_send![native_window, contentView];
            let content_bounds: NSRect = msg_send![content_view, bounds];
            let native_view: Id = msg_send![VIEW_CLASS, alloc];
            let native_view: Id = msg_send![native_view, initWithFrame: content_bounds];
            assert!(!native_view.is_null());

            let accessibility = MacAccessibility::new(native_view.cast(), executor.clone());
            super::accessibility::attach(native_view, accessibility.clone());
            let state = Arc::new(Mutex::new(MacWindowState {
                handle,
                executor,
                native_window,
                native_view: NonNull::new_unchecked(native_view),
                accessibility: Rc::downgrade(&accessibility),
                blurred_view: None,
                frame_source: None,
                idle_wake_link: None,
                idle_wake_link_unavailable: false,
                renderer: renderer::new_renderer(
                    renderer_context,
                    native_window as *mut _,
                    native_view as *mut _,
                    bounds.size.map(|pixels| pixels.0),
                    false,
                ),
                request_frame_callback: None,
                event_callback: None,
                activate_callback: None,
                resize_callback: None,
                moved_callback: None,
                should_close_callback: None,
                close_callback: None,
                appearance_changed_callback: None,
                input_handler: None,
                last_key_equivalent: None,
                synthetic_drag_counter: 0,
                traffic_light_position: titlebar
                    .as_ref()
                    .and_then(|titlebar| titlebar.traffic_light_position),
                traffic_light_frames: None,
                transparent_titlebar: titlebar
                    .as_ref()
                    .is_none_or(|titlebar| titlebar.appears_transparent),
                previous_modifiers_changed_event: None,
                keystroke_for_do_command: None,
                do_command_handled: None,
                external_files_dragged: false,
                first_mouse: false,
                app_owns_titlebar_drag,
                fullscreen_restore_bounds: Bounds::default(),
                simple_fullscreen_state: None,
                cursor_style: CursorStyle::Arrow,
                cursor_visible,
                sheet_parent: None,
                move_tab_to_new_window_callback: None,
                merge_all_windows_callback: None,
                select_next_tab_callback: None,
                select_previous_tab_callback: None,
                toggle_tab_bar_callback: None,
                activated_least_once: false,
                awaiting_initial_occlusion: show,
                missed_display_layer: false,
                in_live_resize: false,
                display_layer_requested_present: false,
                pending_resize: None,
                closed: Arc::new(AtomicBool::new(false)),
                #[cfg(feature = "frame-trace")]
                last_requested_trace_display_tick: None,
                #[cfg(not(feature = "macos-blade"))]
                frame_waits_for_drawable: false,
                #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
                testing_scale_override: None,
                #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
                testing_appearance_override: None,
                #[cfg(feature = "testing-hooks")]
                testing_viewport_size_override: None,
            }));
            let mut window = Self(state, accessibility);

            set_ivar(
                &*native_window,
                WINDOW_STATE_IVAR,
                Arc::into_raw(window.0.clone()) as *mut c_void,
            );
            let _: () = msg_send![native_window, setDelegate: native_window];
            set_ivar(
                &*native_view,
                WINDOW_STATE_IVAR,
                Arc::into_raw(window.0.clone()) as *mut c_void,
            );

            if let Some(title) = titlebar
                .as_ref()
                .and_then(|t| t.title.as_ref().map(AsRef::as_ref))
            {
                window.set_title(title);
            }

            let _: () = msg_send![native_window, setMovable: is_movable.to_objc()];

            if let Some(window_min_size) = window_min_size {
                let min_size = NSSize {
                    width: window_min_size.width.to_f64(),
                    height: window_min_size.height.to_f64(),
                };
                let _: () = msg_send![native_window, setContentMinSize: min_size];
            }

            if titlebar.is_none_or(|titlebar| titlebar.appears_transparent) {
                let _: () = msg_send![native_window, setTitlebarAppearsTransparent: Bool::YES];
                let _: () = msg_send![
                    native_window,
                    setTitleVisibility: NSWindowTitleVisibility::Hidden
                ];
            }

            let _: () = msg_send![
                native_view,
                setAutoresizingMask: NSAutoresizingMaskOptions::ViewWidthSizable
                    | NSAutoresizingMaskOptions::ViewHeightSizable
            ];
            let _: () = msg_send![native_view, setWantsBestResolutionOpenGLSurface: Bool::YES];

            // From winit crate: On Mojave, views automatically become layer-backed shortly after
            // being added to a native_window. Changing the layer-backedness of a view breaks the
            // association between the view and its associated OpenGL context. To work around this,
            // on we explicitly make the view layer-backed up front so that AppKit doesn't do it
            // itself and break the association with its context.
            let _: () = msg_send![native_view, setWantsLayer: Bool::YES];
            let _: () = msg_send![
                native_view,
                setLayerContentsRedrawPolicy: NSViewLayerContentsRedrawPolicy::DuringViewResize
            ];

            let autoreleased_view: Id = msg_send![native_view, autorelease];
            let _: () = msg_send![content_view, addSubview: autoreleased_view];
            let _: bool = msg_send![native_window, makeFirstResponder: native_view];

            let app: Id = msg_send![class!(NSApplication), sharedApplication];
            let main_window: Id = msg_send![app, mainWindow];
            let mut sheet_parent = None;

            match kind {
                WindowKind::Normal | WindowKind::Floating => {
                    if kind == WindowKind::Floating {
                        let _: () = msg_send![native_window, setLevel: NSFloatingWindowLevel];
                    } else {
                        let _: () = msg_send![native_window, setLevel: NSNormalWindowLevel];
                    }
                    let _: () = msg_send![native_window, setAcceptsMouseMovedEvents: Bool::YES];

                    if let Some(tabbing_identifier) = tabbing_identifier {
                        let tabbing_id = ns_string(tabbing_identifier.as_str());
                        let _: () = msg_send![native_window, setTabbingIdentifier: &*tabbing_id];
                    } else {
                        let _: () = msg_send![native_window, setTabbingIdentifier: NIL];
                    }
                }
                WindowKind::PopUp => {
                    // Use a tracking area to allow receiving MouseMoved events even when
                    // the window or application aren't active, which is often the case
                    // e.g. for notification windows.
                    let tracking_area: Id = msg_send![class!(NSTrackingArea), alloc];
                    let tracking_area: Id = msg_send![
                        tracking_area,
                        initWithRect: NSRect::new(NSPoint::new(0., 0.), NSSize::new(0., 0.)),
                        options: NSTrackingMouseEnteredAndExited
                            | NSTrackingMouseMoved
                            | NSTrackingActiveAlways
                            | NSTrackingInVisibleRect,
                        owner: native_view,
                        userInfo: NIL
                    ];
                    let tracking_area: Id = msg_send![tracking_area, autorelease];
                    let _: () = msg_send![native_view, addTrackingArea: tracking_area];

                    let _: () = msg_send![native_window, setLevel: NSPopUpWindowLevel];
                    let _: () = msg_send![
                        native_window,
                        setAnimationBehavior: NSWindowAnimationBehaviorUtilityWindow
                    ];
                    let _: () = msg_send![
                        native_window,
                        setCollectionBehavior: NSWindowCollectionBehavior::CanJoinAllSpaces
                            | NSWindowCollectionBehavior::FullScreenAuxiliary
                    ];
                }
                WindowKind::Dialog => {
                    if !main_window.is_null() {
                        let parent = {
                            let active_sheet: Id = msg_send![main_window, attachedSheet];
                            if active_sheet.is_null() {
                                main_window
                            } else {
                                active_sheet
                            }
                        };
                        let _: () =
                            msg_send![parent, beginSheet: native_window, completionHandler: NIL];
                        sheet_parent = Some(parent);
                    }
                }
            }

            if allows_automatic_window_tabbing
                && !main_window.is_null()
                && main_window != native_window
            {
                let main_style_mask: NSWindowStyleMask = msg_send![main_window, styleMask];
                let main_window_is_fullscreen =
                    main_style_mask.contains(NSWindowStyleMask::FullScreen);
                let user_tabbing_preference = Self::get_user_tabbing_preference()
                    .unwrap_or(UserTabbingPreference::InFullScreen);
                let should_add_as_tab = user_tabbing_preference == UserTabbingPreference::Always
                    || user_tabbing_preference == UserTabbingPreference::InFullScreen
                        && main_window_is_fullscreen;

                if should_add_as_tab {
                    let main_window_can_tab: bool =
                        msg_send![main_window, respondsToSelector: sel!(addTabbedWindow:ordered:)];
                    let main_window_visible: bool = msg_send![main_window, isVisible];

                    if main_window_can_tab && main_window_visible {
                        let _: () = msg_send![
                            main_window,
                            addTabbedWindow: native_window,
                            ordered: NSWindowOrderingMode::Above
                        ];

                        // Ensure the window is visible immediately after adding the tab, since the tab bar is updated with a new entry at this point.
                        // Note: Calling orderFront here can break fullscreen mode (makes fullscreen windows exit fullscreen), so only do this if the main window is not fullscreen.
                        if !main_window_is_fullscreen {
                            let _: () = msg_send![native_window, orderFront: NIL];
                        }
                    }
                }
            }

            if focus && show {
                let _: () = msg_send![native_window, makeKeyAndOrderFront: NIL];
            } else if show {
                let _: () = msg_send![native_window, orderFront: NIL];
            }

            // Set the initial position of the window to the specified origin.
            // Although we already specified the position using `initWithContentRect_styleMask_backing_defer_screen_`,
            // the window position might be incorrect if the main screen (the screen that contains the window that has focus)
            //  is different from the primary screen.
            let _: () = msg_send![native_window, setFrameTopLeftPoint: window_rect.origin];
            {
                let mut window_state = window.0.lock();
                window_state.move_traffic_light();
                window_state.sheet_parent = sheet_parent;
            }

            #[cfg(not(feature = "macos-blade"))]
            {
                #[cfg(feature = "testing-hooks")]
                let skip_prefetch = !show && !focus;
                #[cfg(not(feature = "testing-hooks"))]
                let skip_prefetch = false;
                if !skip_prefetch {
                    // Запускаем предвыборку drawable после добавления view и настройки
                    // `drawableSize` / `contentsScale`, чтобы первый drawable сразу совпал с размером окна.
                    let window_state = MainThreadWindowState(Arc::downgrade(&window.0));
                    window.0.lock().renderer.start_drawable_prefetch(move || {
                        window_state.request_frame_on_main_thread()
                    });
                }
            }

            window
        })
    }

    pub fn active_window() -> Option<AnyWindowHandle> {
        unsafe {
            let app: Id = msg_send![class!(NSApplication), sharedApplication];
            let main_window: Id = msg_send![app, mainWindow];
            if main_window.is_null() {
                return None;
            }

            let is_kind: bool = msg_send![main_window, isKindOfClass: WINDOW_CLASS];
            if is_kind {
                let handle = get_window_state(&*main_window).lock().handle;
                Some(handle)
            } else {
                None
            }
        }
    }

    pub fn ordered_windows() -> Vec<AnyWindowHandle> {
        unsafe {
            let app: Id = msg_send![class!(NSApplication), sharedApplication];
            let windows: Id = msg_send![app, orderedWindows];
            let count: NSUInteger = msg_send![windows, count];

            let mut window_handles = Vec::new();
            for i in 0..count {
                let window: Id = msg_send![windows, objectAtIndex: i];
                let is_kind: bool = msg_send![window, isKindOfClass: WINDOW_CLASS];
                if is_kind {
                    let handle = get_window_state(&*window).lock().handle;
                    window_handles.push(handle);
                }
            }

            window_handles
        }
    }

    pub fn get_user_tabbing_preference() -> Option<UserTabbingPreference> {
        unsafe {
            let defaults: Id = msg_send![class!(NSUserDefaults), standardUserDefaults];
            let domain = ns_string("NSGlobalDomain");
            let key = ns_string("AppleWindowTabbingMode");

            let dict: Id = msg_send![defaults, persistentDomainForName: &*domain];
            let value: Id = if !dict.is_null() {
                msg_send![dict, objectForKey: &*key]
            } else {
                NIL
            };

            let value_str = if !value.is_null() {
                let cstr: *const std::os::raw::c_char = msg_send![value, UTF8String];
                CStr::from_ptr(cstr).to_string_lossy()
            } else {
                "".into()
            };

            match value_str.as_ref() {
                "manual" => Some(UserTabbingPreference::Never),
                "always" => Some(UserTabbingPreference::Always),
                _ => Some(UserTabbingPreference::InFullScreen),
            }
        }
    }
}

impl Drop for MacWindow {
    fn drop(&mut self) {
        let mut this = self.0.lock();
        this.renderer.destroy();
        let window = this.native_window;
        let sheet_parent = this.sheet_parent.take();
        let simple_fullscreen_state = this.simple_fullscreen_state.take();
        this.frame_source.take();
        this.idle_wake_link.take();
        unsafe {
            let _: () = msg_send![this.native_window, setDelegate: NIL];
        }
        this.input_handler.take();
        this.executor
            .spawn(async move {
                unsafe {
                    if simple_fullscreen_state.is_some() {
                        pop_simple_fullscreen_presentation_options();
                    }
                    if let Some(parent) = sheet_parent {
                        let _: () = msg_send![parent, endSheet: window];
                    }
                    let _: () = msg_send![window, close];
                    let _: Id = msg_send![window, autorelease];
                }
            })
            .detach();
    }
}

/// Выполняет `f`, только если окно ещё не закрыто.
///
/// Нужен для отложенных задач на главном потоке, обращающихся к `native_window`:
/// отправка сообщений освобождённому окну AppKit приводит к падению.
fn if_window_not_closed(closed: Arc<AtomicBool>, f: impl FnOnce()) {
    if !closed.load(Ordering::Acquire) {
        f();
    }
}

impl PlatformWindow for MacWindow {
    fn bounds(&self) -> Bounds<Pixels> {
        self.0.as_ref().lock().bounds()
    }

    fn window_bounds(&self) -> WindowBounds {
        self.0.as_ref().lock().window_bounds()
    }

    fn is_maximized(&self) -> bool {
        self.0.as_ref().lock().is_maximized()
    }

    fn content_size(&self) -> Size<Pixels> {
        self.0.as_ref().lock().content_size()
    }

    fn resize(&mut self, size: Size<Pixels>) {
        let mut this = self.0.lock();
        if this.closed.load(Ordering::Acquire) {
            return;
        }
        // Вызов `setContentSize:` синхронно входит в `setFrameSize:` -> `resize_callback`
        // (`App::update_window_id`), когда `AppCell` уже заимствован изменяемо и окно изъято
        // из `cx.windows`, поэтому откладываем его на следующий виток main queue с коалесцированием.
        if !enqueue_pending_resize(&mut this.pending_resize, size) {
            return;
        }
        let window_state = self.0.clone();
        this.executor
            .spawn(async move {
                let Some((window, size)) = ({
                    let mut lock = window_state.lock();
                    let closed = lock.closed.load(Ordering::Acquire);
                    take_pending_resize(&mut lock.pending_resize, closed)
                        .map(|size| (lock.native_window, size))
                }) else {
                    return;
                };
                unsafe {
                    let content_size = NSSize {
                        width: size.width.0 as f64,
                        height: size.height.0 as f64,
                    };
                    let _: () = msg_send![window, setContentSize: content_size];
                }
            })
            .detach();
    }

    fn merge_all_windows(&self) {
        let native_window = self.0.lock().native_window;
        extern "C" fn merge_windows_async(context: *mut std::ffi::c_void) {
            unsafe {
                let native_window = context as Id;
                let _: () = msg_send![native_window, mergeAllWindows: NIL];
            }
        }

        unsafe {
            dispatch2::DispatchQueue::main()
                .exec_async_f(native_window as *mut std::ffi::c_void, merge_windows_async);
        }
    }

    fn move_tab_to_new_window(&self) {
        let native_window = self.0.lock().native_window;
        extern "C" fn move_tab_async(context: *mut std::ffi::c_void) {
            unsafe {
                let native_window = context as Id;
                let _: () = msg_send![native_window, moveTabToNewWindow: NIL];
                let _: () = msg_send![native_window, makeKeyAndOrderFront: NIL];
            }
        }

        unsafe {
            dispatch2::DispatchQueue::main()
                .exec_async_f(native_window as *mut std::ffi::c_void, move_tab_async);
        }
    }

    fn toggle_window_tab_overview(&self) {
        let native_window = self.0.lock().native_window;
        unsafe {
            let _: () = msg_send![native_window, toggleTabOverview: NIL];
        }
    }

    fn set_tabbing_identifier(&self, tabbing_identifier: Option<String>) {
        let native_window = self.0.lock().native_window;
        unsafe {
            let allows_automatic_window_tabbing = tabbing_identifier.is_some();
            let _: () = msg_send![
                class!(NSWindow),
                setAllowsAutomaticWindowTabbing: allows_automatic_window_tabbing.to_objc()
            ];

            if let Some(tabbing_identifier) = tabbing_identifier {
                let tabbing_id = ns_string(tabbing_identifier.as_str());
                let _: () = msg_send![native_window, setTabbingIdentifier: &*tabbing_id];
            } else {
                let _: () = msg_send![native_window, setTabbingIdentifier: NIL];
            }
        }
    }

    fn set_traffic_light_position(&self, position: Point<Pixels>) {
        let mut state = self.0.lock();
        state.traffic_light_position = Some(position);
        state.move_traffic_light();
    }

    fn scale_factor(&self) -> f32 {
        self.0.as_ref().lock().scale_factor()
    }

    fn appearance(&self) -> WindowAppearance {
        let state = self.0.lock();
        #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
        if let Some(override_appearance) = state.testing_appearance_override {
            return override_appearance;
        }
        unsafe {
            let appearance: Id = msg_send![state.native_window, effectiveAppearance];
            WindowAppearance::from_native(appearance)
        }
    }

    fn display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        unsafe {
            let screen: Id = msg_send![self.0.lock().native_window, screen];
            if screen.is_null() {
                return None;
            }
            let device_description: Id = msg_send![screen, deviceDescription];
            let key = ns_string("NSScreenNumber");
            let screen_number: Id = msg_send![device_description, valueForKey: &*key];

            let screen_number: u32 = msg_send![screen_number, unsignedIntValue];

            Some(Rc::new(MacDisplay(screen_number)))
        }
    }

    fn mouse_position(&self) -> Point<Pixels> {
        let position: NSPoint = unsafe {
            msg_send![
                self.0.lock().native_window,
                mouseLocationOutsideOfEventStream
            ]
        };
        convert_mouse_position(position, self.content_size().height)
    }

    fn modifiers(&self) -> Modifiers {
        unsafe {
            let modifiers: NSEventModifierFlags = msg_send![class!(NSEvent), modifierFlags];

            let control = modifiers.contains(NSEventModifierFlags::Control);
            let alt = modifiers.contains(NSEventModifierFlags::Option);
            let shift = modifiers.contains(NSEventModifierFlags::Shift);
            let command = modifiers.contains(NSEventModifierFlags::Command);
            let function = modifiers.contains(NSEventModifierFlags::Function);

            Modifiers {
                control,
                alt,
                shift,
                platform: command,
                function,
            }
        }
    }

    fn capslock(&self) -> Capslock {
        unsafe {
            let modifiers: NSEventModifierFlags = msg_send![class!(NSEvent), modifierFlags];

            Capslock {
                on: modifiers.contains(NSEventModifierFlags::CapsLock),
            }
        }
    }

    fn set_input_handler(&mut self, input_handler: PlatformInputHandler) {
        self.0.as_ref().lock().input_handler = Some(input_handler);
    }

    fn take_input_handler(&mut self) -> Option<PlatformInputHandler> {
        self.0.as_ref().lock().input_handler.take()
    }

    fn prompt(
        &self,
        level: PromptLevel,
        msg: &str,
        detail: Option<&str>,
        answers: &[PromptButton],
    ) -> Option<oneshot::Receiver<usize>> {
        // Первая кнопка NSAlert сохраняет Return, а Cancel сохраняет Escape, но начальный
        // фокус клавиатуры по умолчанию попадает на Cancel, делая среднюю кнопку диалогов
        // вроде «Save / Don't Save / Cancel» недоступной с клавиатуры. Переводим фокус
        // на последнюю не-Cancel кнопку с индексом > 0.
        let initial_focus_ix = answers
            .iter()
            .enumerate()
            .rev()
            .find(|(_, label)| !label.is_cancel())
            .map(|(ix, _)| ix)
            .filter(|&ix| ix > 0);

        let mtm =
            MainThreadMarker::new().expect("MacWindow::prompt must be called on the main thread");
        let alert = NSAlert::new(mtm);
        alert.setAlertStyle(match level {
            PromptLevel::Critical => NSAlertStyle::Critical,
            PromptLevel::Warning => NSAlertStyle::Warning,
            PromptLevel::Info => NSAlertStyle::Informational,
        });
        let message = NSString::from_str(msg);
        alert.setMessageText(message.as_ref());

        if let Some(detail) = detail {
            let detail_text = NSString::from_str(detail);
            alert.setInformativeText(detail_text.as_ref());
        }

        let mut initial_focus_button: Option<Retained<NSButton>> = None;
        for (ix, answer) in answers.iter().enumerate() {
            let title = NSString::from_str(answer.label());
            let button = alert.addButtonWithTitle(&title);
            button.setTag(ix as NSInteger);

            if answer.is_cancel() {
                if let Some(key) = core::char::from_u32(super::events::ESCAPE_KEY as u32) {
                    let key = NSString::from_str(&key.to_string());
                    button.setKeyEquivalent(&key);
                }
            } else if Some(ix) == initial_focus_ix {
                initial_focus_button = Some(button);
            }
        }

        if let Some(button) = initial_focus_button {
            alert.window().setInitialFirstResponder(Some(&button));
        }

        let (done_tx, done_rx) = oneshot::channel();
        let done_tx = Cell::new(Some(done_tx));

        let block = RcBlock::new(move |answer: NSModalResponse| {
            if let Some(done_tx) = done_tx.take()
                && let Ok(index) = answer.try_into()
            {
                done_tx.send(index).ok();
            }
        });

        let lock = self.0.lock();
        let native_window = lock.native_window;
        let closed = lock.closed.clone();
        let executor = lock.executor.clone();
        executor
            .spawn(async move {
                if_window_not_closed(closed, move || {
                    // SAFETY: `native_window` указывает на живой `NSWindow`/`NSPanel`, пока
                    // флаг `closed` не выставлен в `close_window`.
                    let sheet_window: &NSWindow = unsafe { &*native_window.cast::<NSWindow>() };
                    alert.beginSheetModalForWindow_completionHandler(sheet_window, Some(&block));
                });
            })
            .detach();

        Some(done_rx)
    }

    fn activate(&self) {
        let lock = self.0.lock();
        let window = lock.native_window;
        let closed = lock.closed.clone();
        let executor = lock.executor.clone();
        executor
            .spawn(async move {
                if_window_not_closed(closed, || unsafe {
                    let _: () = msg_send![window, makeKeyAndOrderFront: NIL];
                });
            })
            .detach();
    }

    fn is_active(&self) -> bool {
        unsafe { msg_send![self.0.lock().native_window, isKeyWindow] }
    }

    // is_hovered is unused on macOS. See Window::is_window_hovered.
    fn is_hovered(&self) -> bool {
        false
    }

    fn set_title(&mut self, title: &str) {
        unsafe {
            let app: Id = msg_send![class!(NSApplication), sharedApplication];
            let window = self.0.lock().native_window;
            let title = ns_string(title);
            let _: () = msg_send![
                app,
                changeWindowsItem: window,
                title: &*title,
                filename: Bool::NO
            ];
            let _: () = msg_send![window, setTitle: &*title];
            self.0.lock().move_traffic_light();
        }
    }

    fn get_title(&self) -> String {
        unsafe {
            let title: Id = msg_send![self.0.lock().native_window, title];
            if title.is_null() {
                "".to_string()
            } else {
                title.to_str().to_string()
            }
        }
    }

    fn set_app_id(&mut self, _app_id: &str) {}

    fn set_visible(&self, visible: bool) {
        let lock = self.0.lock();
        let window = lock.native_window;
        let closed = lock.closed.clone();
        let executor = lock.executor.clone();
        executor
            .spawn(async move {
                if_window_not_closed(closed, || unsafe {
                    if visible {
                        let _: () = msg_send![window, orderFront: NIL];
                    } else {
                        let _: () = msg_send![window, orderOut: NIL];
                    }
                });
            })
            .detach();
    }

    fn request_attention(&self) {
        if self.is_active() {
            return;
        }
        let executor = self.0.lock().executor.clone();
        executor
            .spawn(async move {
                unsafe {
                    let app: Id = msg_send![class!(NSApplication), sharedApplication];
                    let _: NSInteger = msg_send![
                        app,
                        requestUserAttention: NSRequestUserAttentionType::InformationalRequest
                    ];
                }
            })
            .detach();
    }

    fn set_document_path(&self, path: Option<&std::path::Path>) {
        let window = self.0.lock().native_window;
        unsafe {
            let filename = path
                .and_then(|path| path.to_str())
                .map(ns_string)
                .unwrap_or_else(|| ns_string(""));
            let _: () = msg_send![window, setRepresentedFilename: &*filename];
        }
    }

    fn play_system_bell(&self) {
        NSBeep();
    }

    fn set_background_appearance(&self, background_appearance: WindowBackgroundAppearance) {
        let mut this = self.0.as_ref().lock();

        let opaque = background_appearance == WindowBackgroundAppearance::Opaque;
        this.renderer.update_transparency(!opaque);

        unsafe {
            let _: () = msg_send![this.native_window, setOpaque: opaque.to_objc()];
            let alpha = if opaque { 1f64 } else { 0.0001f64 };
            // Not using `+[NSColor clearColor]` to avoid broken shadow.
            let background_color: Id = msg_send![
                class!(NSColor),
                colorWithSRGBRed: 0f64,
                green: 0f64,
                blue: 0f64,
                alpha: alpha
            ];
            let _: () = msg_send![this.native_window, setBackgroundColor: background_color];

            if background_appearance != WindowBackgroundAppearance::Blurred {
                if let Some(blur_view) = this.blurred_view {
                    let _: () = msg_send![blur_view, removeFromSuperview];
                    this.blurred_view = None;
                }
            } else if this.blurred_view.is_none() {
                let content_view: Id = msg_send![this.native_window, contentView];
                let frame: NSRect = msg_send![content_view, bounds];
                let blur_view: Id = msg_send![BLURRED_VIEW_CLASS, alloc];
                let blur_view: Id = msg_send![blur_view, initWithFrame: frame];
                let _: () = msg_send![
                    blur_view,
                    setAutoresizingMask: NSAutoresizingMaskOptions::ViewWidthSizable
                        | NSAutoresizingMaskOptions::ViewHeightSizable
                ];

                let _: () = msg_send![
                    content_view,
                    addSubview: blur_view,
                    positioned: NSWindowOrderingMode::Below,
                    relativeTo: NIL
                ];
                let blur_view: Id = msg_send![blur_view, autorelease];
                this.blurred_view = Some(blur_view);
            }
        }
    }

    fn set_edited(&mut self, edited: bool) {
        unsafe {
            let window = self.0.lock().native_window;
            let _: () = msg_send![window, setDocumentEdited: edited.to_objc()];
        }

        // Changing the document edited state resets the traffic light position,
        // so we have to move it again.
        self.0.lock().move_traffic_light();
    }

    fn show_character_palette(&self) {
        let this = self.0.lock();
        let window = this.native_window;
        let closed = this.closed.clone();
        this.executor
            .spawn(async move {
                if_window_not_closed(closed, || unsafe {
                    let app: Id = msg_send![class!(NSApplication), sharedApplication];
                    let _: () = msg_send![app, orderFrontCharacterPalette: window];
                });
            })
            .detach();
    }

    fn minimize(&self) {
        let window = self.0.lock().native_window;
        unsafe {
            let _: () = msg_send![window, miniaturize: NIL];
        }
    }

    fn zoom(&self) {
        let this = self.0.lock();
        let window = this.native_window;
        let closed = this.closed.clone();
        this.executor
            .spawn(async move {
                if_window_not_closed(closed, || unsafe {
                    let _: () = msg_send![window, zoom: NIL];
                });
            })
            .detach();
    }

    fn toggle_fullscreen(&self) {
        let this = self.0.lock();
        let window = this.native_window;
        let closed = this.closed.clone();
        this.executor
            .spawn(async move {
                if_window_not_closed(closed, || unsafe {
                    let _: () = msg_send![window, toggleFullScreen: NIL];
                });
            })
            .detach();
    }

    fn is_fullscreen(&self) -> bool {
        let this = self.0.lock();
        let window = this.native_window;

        unsafe {
            let style_mask: NSWindowStyleMask = msg_send![window, styleMask];
            style_mask.contains(NSWindowStyleMask::FullScreen)
        }
    }

    fn toggle_simple_fullscreen(&self) {
        let mut this = self.0.lock();
        let Some(plan) = this.toggle_simple_fullscreen() else {
            return;
        };
        let window = this.native_window;
        let view = this.native_view.as_ptr();
        let closed = this.closed.clone();
        this.executor
            .spawn(async move {
                if_window_not_closed(closed, || unsafe {
                    apply_simple_fullscreen_plan(window, view, plan);
                });
            })
            .detach();
    }

    fn is_simple_fullscreen(&self) -> bool {
        self.0.lock().simple_fullscreen_state.is_some()
    }

    fn on_request_frame(&self, callback: Box<dyn FnMut(RequestFrameOptions)>) {
        let mut lock = self.0.as_ref().lock();
        lock.request_frame_callback = Some(callback);
        if mem::take(&mut lock.missed_display_layer) && !lock.closed.load(Ordering::Acquire) {
            let layer = lock.renderer.layer_ptr() as Id;
            drop(lock);
            unsafe {
                let _: () = msg_send![layer, setNeedsDisplay];
            }
        }
    }

    fn request_frame(&self) {
        if let Some(frame_source) = self.0.as_ref().lock().frame_source.as_ref() {
            frame_source.request_frame();
        }
    }

    fn on_input(&self, callback: Box<dyn FnMut(PlatformInput) -> crate::DispatchEventResult>) {
        self.0.as_ref().lock().event_callback = Some(callback);
    }

    fn update_accessibility(&self, tree: accesskit::TreeUpdate) {
        self.1.update(tree);
    }

    fn on_accessibility_action(&self, callback: Box<dyn FnMut(accesskit::ActionRequest)>) {
        self.1.on_action(callback);
    }

    fn is_accessibility_active(&self) -> bool {
        self.1.is_active()
    }

    fn on_accessibility_activate(&self, callback: Box<dyn FnMut()>) {
        self.1.on_activate(callback);
    }

    fn on_active_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        self.0.as_ref().lock().activate_callback = Some(callback);
    }

    fn on_hover_status_change(&self, _: Box<dyn FnMut(bool)>) {}

    fn on_resize(&self, callback: Box<dyn FnMut(Size<Pixels>, f32)>) {
        self.0.as_ref().lock().resize_callback = Some(callback);
    }

    fn on_moved(&self, callback: Box<dyn FnMut()>) {
        self.0.as_ref().lock().moved_callback = Some(callback);
    }

    fn on_should_close(&self, callback: Box<dyn FnMut() -> bool>) {
        self.0.as_ref().lock().should_close_callback = Some(callback);
    }

    fn on_close(&self, callback: Box<dyn FnOnce()>) {
        self.0.as_ref().lock().close_callback = Some(callback);
    }

    fn on_hit_test_window_control(&self, _callback: Box<dyn FnMut() -> Option<WindowControlArea>>) {
    }

    fn on_appearance_changed(&self, callback: Box<dyn FnMut()>) {
        self.0.lock().appearance_changed_callback = Some(callback);
    }

    fn tabbed_windows(&self) -> Option<Vec<SystemWindowTab>> {
        unsafe {
            let windows: Id = msg_send![self.0.lock().native_window, tabbedWindows];
            if windows.is_null() {
                return None;
            }

            let count: NSUInteger = msg_send![windows, count];
            let mut result = Vec::new();
            for i in 0..count {
                let window: Id = msg_send![windows, objectAtIndex: i];
                let is_kind: bool = msg_send![window, isKindOfClass: WINDOW_CLASS];
                if is_kind {
                    let handle = get_window_state(&*window).lock().handle;
                    let title: Id = msg_send![window, title];
                    let title = SharedString::from(title.to_str().to_string());

                    result.push(SystemWindowTab::new(title, handle));
                }
            }

            Some(result)
        }
    }

    fn tab_bar_visible(&self) -> bool {
        unsafe {
            let tab_group: Id = msg_send![self.0.lock().native_window, tabGroup];
            if tab_group.is_null() {
                false
            } else {
                msg_send![tab_group, isTabBarVisible]
            }
        }
    }

    fn on_move_tab_to_new_window(&self, callback: Box<dyn FnMut()>) {
        self.0.as_ref().lock().move_tab_to_new_window_callback = Some(callback);
    }

    fn on_merge_all_windows(&self, callback: Box<dyn FnMut()>) {
        self.0.as_ref().lock().merge_all_windows_callback = Some(callback);
    }

    fn on_select_next_tab(&self, callback: Box<dyn FnMut()>) {
        self.0.as_ref().lock().select_next_tab_callback = Some(callback);
    }

    fn on_select_previous_tab(&self, callback: Box<dyn FnMut()>) {
        self.0.as_ref().lock().select_previous_tab_callback = Some(callback);
    }

    fn on_toggle_tab_bar(&self, callback: Box<dyn FnMut()>) {
        self.0.as_ref().lock().toggle_tab_bar_callback = Some(callback);
    }

    fn draw(&self, scene: &crate::Scene) {
        #[cfg(feature = "frame-trace")]
        let record_stage = |kind| {
            if !crate::frame_trace::is_detailed_enabled() {
                return;
            }
            let mut event = crate::frame_trace::FrameTraceEvent::now(kind);
            scene.populate_frame_trace_event(&mut event);
            crate::frame_trace::record(event);
        };
        #[cfg(feature = "frame-trace")]
        record_stage(crate::frame_trace::FrameTraceEventKind::PlatformDrawRequested);
        let mut state = self.0.lock();
        #[cfg(feature = "frame-trace")]
        record_stage(crate::frame_trace::FrameTraceEventKind::PlatformDrawStarted);
        state.renderer.draw(scene);
    }

    #[cfg(all(feature = "testing-hooks", not(feature = "macos-blade")))]
    fn testing_render_offscreen(
        &self,
        scene: &crate::Scene,
        frame_id: u64,
        request: crate::testing_hooks::OffscreenRenderRequest,
    ) -> anyhow::Result<crate::testing_hooks::OffscreenFrame> {
        let mut state = self.0.lock();
        let logical_size = state.content_size();
        let scale = request
            .scale_override
            .unwrap_or_else(|| state.scale_factor());
        state
            .renderer
            .render_offscreen(scene, logical_size, scale, frame_id, request)
    }

    #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
    fn testing_set_scale_factor_override(&self, scale: Option<f32>) {
        self.0.lock().testing_scale_override =
            scale.filter(|value| value.is_finite() && *value > 0.0);
    }

    #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
    fn testing_set_appearance_override(&self, appearance: Option<WindowAppearance>) {
        self.0.lock().testing_appearance_override = appearance;
    }

    #[cfg(feature = "testing-hooks")]
    fn testing_set_viewport_size_override(&self, size: Option<Size<Pixels>>) {
        self.0.lock().testing_viewport_size_override = size.filter(|value| {
            value.width.0.is_finite()
                && value.height.0.is_finite()
                && value.width.0 > 0.0
                && value.height.0 > 0.0
        });
    }

    #[cfg(feature = "testing-hooks")]
    fn testing_native_window_id(&self) -> Option<u32> {
        let native_window = self.0.lock().native_window;
        if native_window.is_null() {
            return None;
        }
        // SAFETY: `windowNumber` is a standard NSWindow getter returning `NSInteger` (`CGWindowID` when > 0).
        let window_number: NSInteger = unsafe { msg_send![native_window, windowNumber] };
        u32::try_from(window_number).ok().filter(|id| *id != 0)
    }

    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        self.0.lock().renderer.sprite_atlas().clone()
    }

    #[cfg(not(feature = "macos-blade"))]
    fn raster_tile_lookup(
        &self,
        cache: &crate::RasterCacheHandle,
        key: crate::RasterTileKey,
        revision: crate::RasterTileRevision,
    ) -> crate::RasterTileLookup {
        self.0
            .lock()
            .renderer
            .raster_tile_lookup(cache, key, revision)
    }

    #[cfg(not(feature = "macos-blade"))]
    fn raster_cache_stats(&self, cache: &crate::RasterCacheHandle) -> crate::RasterCacheStats {
        self.0.lock().renderer.raster_cache_stats(cache)
    }

    #[cfg(not(feature = "macos-blade"))]
    fn release_raster_cache(&self, cache: &crate::RasterCacheHandle) {
        self.0.lock().renderer.release_raster_cache(cache);
    }

    #[cfg(not(feature = "macos-blade"))]
    fn take_presented_frame_samples(&self) -> Vec<crate::FramePresentationSample> {
        self.0.lock().renderer.take_presented_frame_samples()
    }

    #[cfg(not(feature = "macos-blade"))]
    fn take_raster_compositor_presentation_samples(
        &self,
    ) -> Vec<crate::RasterCompositorPresentationSample> {
        self.0
            .lock()
            .renderer
            .take_raster_compositor_presentation_samples()
    }

    #[cfg(not(feature = "macos-blade"))]
    fn latch_raster_compositor_transform(
        &self,
        handle: &crate::RasterCompositorTransformHandle,
    ) -> bool {
        self.0
            .lock()
            .renderer
            .latch_raster_compositor_transform(handle.id())
    }

    fn gpu_specs(&self) -> Option<crate::GpuSpecs> {
        None
    }

    fn update_ime_position(&self, _bounds: Bounds<Pixels>) {
        let executor = self.0.lock().executor.clone();
        executor
            .spawn(async move {
                unsafe {
                    let input_context: Id =
                        msg_send![class!(NSTextInputContext), currentInputContext];
                    if input_context.is_null() {
                        return;
                    }
                    let _: () = msg_send![input_context, invalidateCharacterCoordinates];
                }
            })
            .detach()
    }

    fn titlebar_double_click(&self, is_resizable: bool, is_minimizable: bool) {
        let this = self.0.lock();
        let window = this.native_window;
        let closed = this.closed.clone();
        this.executor
            .spawn(async move {
                if_window_not_closed(closed, || unsafe {
                    let defaults: Id = msg_send![class!(NSUserDefaults), standardUserDefaults];
                    let domain = ns_string("NSGlobalDomain");
                    let key = ns_string("AppleActionOnDoubleClick");

                    let dict: Id = msg_send![defaults, persistentDomainForName: &*domain];
                    let action: Id = if !dict.is_null() {
                        msg_send![dict, objectForKey: &*key]
                    } else {
                        NIL
                    };

                    let action_str = if !action.is_null() {
                        let cstr: *const std::os::raw::c_char = msg_send![action, UTF8String];
                        CStr::from_ptr(cstr).to_string_lossy()
                    } else {
                        "".into()
                    };

                    match action_str.as_ref() {
                        "None" => {
                            // "Do Nothing" selected, so do no action
                        }
                        "Minimize" => {
                            if is_minimizable {
                                let _: () = msg_send![window, miniaturize: NIL];
                            }
                        }
                        "Maximize" => {
                            if is_resizable {
                                let _: () = msg_send![window, zoom: NIL];
                            }
                        }
                        "Fill" => {
                            // There is no documented API for "Fill" action, so we'll just zoom the window
                            if is_resizable {
                                let _: () = msg_send![window, zoom: NIL];
                            }
                        }
                        _ => {
                            if is_resizable {
                                let _: () = msg_send![window, zoom: NIL];
                            }
                        }
                    }
                });
            })
            .detach();
    }

    fn start_window_move(&self) {
        let this = self.0.lock();
        let window = this.native_window;

        unsafe {
            let app: Id = msg_send![class!(NSApplication), sharedApplication];
            let event: Id = msg_send![app, currentEvent];
            let _: () = msg_send![window, performWindowDragWithEvent: event];
        }
    }

    fn start_file_drag(&self, paths: &[std::path::PathBuf]) -> anyhow::Result<()> {
        if paths.is_empty() {
            anyhow::bail!("start_file_drag requires at least one file path");
        }
        let validated_paths: Vec<String> = paths
            .iter()
            .map(|path| {
                path.to_str()
                    .map(str::to_owned)
                    .ok_or_else(|| anyhow::anyhow!("non-UTF-8 file path: {path:?}"))
            })
            .collect::<anyhow::Result<_>>()?;

        let native_view: Id = {
            let mut this = self.0.lock();
            this.synthetic_drag_counter = 0;
            this.native_view.as_ptr()
        };

        let current_event: Id = unsafe {
            let app: Id = msg_send![class!(NSApplication), sharedApplication];
            msg_send![app, currentEvent]
        };
        if current_event == NIL {
            anyhow::bail!("no active NSEvent available to begin system file drag");
        }

        struct SendId(Id);
        unsafe impl Send for SendId {}

        unsafe {
            let _: Id = msg_send![native_view, retain];
            let _: Id = msg_send![current_event, retain];
        }
        let view_ref = SendId(native_view);
        let event_ref = SendId(current_event);

        // Запускаем `beginDraggingSessionWithItems:` асинхронно в следующем такте main queue,
        // чтобы вложенный tracking runloop AppKit никогда не выполнялся под `MacWindowState::lock()`
        // или `AppCell::borrow_mut()`.
        dispatch2::DispatchQueue::main().exec_async(move || {
            let view_ref = view_ref;
            let event_ref = event_ref;
            unsafe {
                let source_class = file_dragging_source_class();
                let source: Id = msg_send![source_class, new];
                let workspace: Id = msg_send![class!(NSWorkspace), sharedWorkspace];
                let location_in_window: NSPoint = msg_send![event_ref.0, locationInWindow];
                let location_in_view: NSPoint =
                    msg_send![view_ref.0, convertPoint: location_in_window, fromView: NIL];

                let items: Id =
                    msg_send![class!(NSMutableArray), arrayWithCapacity: validated_paths.len()];
                for (index, path) in validated_paths.iter().enumerate() {
                    let ns_path = ns_string(path);
                    let file_url: Id = msg_send![class!(NSURL), fileURLWithPath: &*ns_path];
                    if file_url == NIL {
                        continue;
                    }
                    let item: Id = msg_send![class!(NSDraggingItem), alloc];
                    let item: Id = msg_send![item, initWithPasteboardWriter: file_url];
                    if item == NIL {
                        continue;
                    }
                    let icon: Id = msg_send![workspace, iconForFile: &*ns_path];
                    let offset = (index as f64) * 4.0;
                    let frame = NSRect {
                        origin: NSPoint {
                            x: location_in_view.x - 16.0 + offset,
                            y: location_in_view.y - 16.0 - offset,
                        },
                        size: NSSize {
                            width: 32.0,
                            height: 32.0,
                        },
                    };
                    let _: () = msg_send![item, setDraggingFrame: frame, contents: icon];
                    let _: () = msg_send![items, addObject: item];
                    let _: () = msg_send![item, release];
                }

                let count: usize = msg_send![items, count];
                if count > 0 {
                    let _: Id = msg_send![
                        view_ref.0,
                        beginDraggingSessionWithItems: items,
                        event: event_ref.0,
                        source: source
                    ];
                }

                let _: () = msg_send![source, release];
                let _: () = msg_send![event_ref.0, release];
                let _: () = msg_send![view_ref.0, release];
            }
        });

        Ok(())
    }
}

fn file_dragging_source_class() -> &'static AnyClass {
    static CLASS: std::sync::LazyLock<&'static AnyClass> = std::sync::LazyLock::new(|| {
        extern "C" fn source_operation_mask(
            _this: &'static AnyObject,
            _sel: Sel,
            _session: Id,
            _context: isize,
        ) -> usize {
            // NSDragOperationCopy = 1
            1
        }
        let mut decl = ClassBuilder::new(c"GPUIFileDraggingSource", class!(NSObject))
            .expect("GPUIFileDraggingSource class registration failed");
        unsafe {
            decl.add_method(
                sel!(draggingSession:sourceOperationMaskForDraggingContext:),
                source_operation_mask as extern "C" fn(&'static AnyObject, Sel, Id, isize) -> usize,
            );
        }
        decl.register()
    });
    *CLASS
}

impl rwh::HasWindowHandle for MacWindow {
    fn window_handle(&self) -> Result<rwh::WindowHandle<'_>, rwh::HandleError> {
        // SAFETY: The AppKitWindowHandle is a wrapper around a pointer to an NSView
        unsafe {
            Ok(rwh::WindowHandle::borrow_raw(rwh::RawWindowHandle::AppKit(
                rwh::AppKitWindowHandle::new(self.0.lock().native_view.cast()),
            )))
        }
    }
}

impl rwh::HasDisplayHandle for MacWindow {
    fn display_handle(&self) -> Result<rwh::DisplayHandle<'_>, rwh::HandleError> {
        // SAFETY: This is a no-op on macOS
        unsafe {
            Ok(rwh::DisplayHandle::borrow_raw(
                rwh::AppKitDisplayHandle::new().into(),
            ))
        }
    }
}

fn get_scale_factor(native_window: Id) -> f32 {
    let factor = unsafe {
        let screen: Id = msg_send![native_window, screen];
        if screen.is_null() {
            return 2.0;
        }
        let scale: f64 = msg_send![screen, backingScaleFactor];
        scale as f32
    };

    // We are not certain what triggers this, but it seems that sometimes
    // this method would return 0 (https://github.com/zed-industries/zed/issues/6412)
    // It seems most likely that this would happen if the window has no screen
    // (if it is off-screen), though we'd expect to see viewDidChangeBackingProperties before
    // it was rendered for real.
    // Regardless, attempt to avoid the issue here.
    if factor == 0.0 { 2. } else { factor }
}

unsafe fn get_window_state(object: &AnyObject) -> Arc<Mutex<MacWindowState>> {
    unsafe {
        let raw: *mut c_void = *get_ivar(object, WINDOW_STATE_IVAR);
        let rc1 = Arc::from_raw(raw as *mut Mutex<MacWindowState>);
        let rc2 = rc1.clone();
        mem::forget(rc1);
        rc2
    }
}

/// Слабая ссылка на состояние окна для вспомогательного потока. Состояние разыменовывается
/// только на главном потоке, в `request_frame_on_main_thread_callback`.
#[cfg(not(feature = "macos-blade"))]
struct MainThreadWindowState(std::sync::Weak<Mutex<MacWindowState>>);

// SAFETY: из другого потока ссылка только клонируется и освобождается: счётчики `Arc`
// атомарны. `upgrade` и доступ к состоянию выполняются на главном потоке.
#[cfg(not(feature = "macos-blade"))]
unsafe impl Send for MainThreadWindowState {}

#[cfg(not(feature = "macos-blade"))]
impl MainThreadWindowState {
    fn request_frame_on_main_thread(&self) {
        let context = Box::into_raw(Box::new(MainThreadWindowState(self.0.clone())));
        unsafe {
            dispatch2::DispatchQueue::main().exec_async_f(
                context as *mut c_void,
                request_frame_on_main_thread_callback,
            );
        }
    }
}

#[cfg(not(feature = "macos-blade"))]
extern "C" fn request_frame_on_main_thread_callback(context: *mut c_void) {
    let window_state = unsafe { Box::from_raw(context as *mut MainThreadWindowState) };
    let Some(window_state) = window_state.0.upgrade() else {
        return;
    };
    // Остановленный DisplayLink (окно скрыто или идёт синхронный кадр) не теряет показ:
    // признак отложенного показа прочитает первый такт после запуска.
    if let Some(frame_source) = window_state.lock().frame_source.as_ref() {
        frame_source.request_frame();
    }
}

unsafe fn drop_window_state(object: &AnyObject) {
    unsafe {
        let raw: *mut c_void = *get_ivar(object, WINDOW_STATE_IVAR);
        drop(Arc::from_raw(raw as *mut Mutex<MacWindowState>));
    }
}

extern "C" fn yes(_: &AnyObject, _: Sel) -> Bool {
    Bool::YES
}

extern "C" fn dealloc_window(this: &AnyObject, _: Sel) {
    unsafe {
        drop_window_state(this);
        let _: () = msg_send![super(this, class!(NSWindow)), dealloc];
    }
}

extern "C" fn dealloc_view(this: &mut AnyObject, _: Sel) {
    unsafe {
        super::accessibility::detach(this);
        drop_window_state(this);
        let _: () = msg_send![super(this, class!(NSView)), dealloc];
    }
}

extern "C" fn handle_key_equivalent(this: &AnyObject, _: Sel, native_event: Id) -> Bool {
    handle_key_event(this, native_event, true)
}

extern "C" fn handle_key_down(this: &AnyObject, _: Sel, native_event: Id) {
    handle_key_event(this, native_event, false);
}

extern "C" fn handle_key_up(this: &AnyObject, _: Sel, native_event: Id) {
    handle_key_event(this, native_event, false);
}

#[cfg(feature = "frame-trace")]
fn frame_trace_input_metadata(
    event: &PlatformInput,
) -> (
    crate::frame_trace::FrameTraceInputKind,
    crate::frame_trace::FrameTraceInputPhase,
) {
    use crate::frame_trace::{FrameTraceInputKind as Kind, FrameTraceInputPhase as Phase};

    let touch_phase = |phase: crate::TouchPhase| match phase {
        crate::TouchPhase::Started => Phase::Started,
        crate::TouchPhase::Moved => Phase::Moved,
        crate::TouchPhase::Ended => Phase::Ended,
    };
    match event {
        PlatformInput::KeyDown(_) => (Kind::KeyDown, Phase::Started),
        PlatformInput::KeyUp(_) => (Kind::KeyUp, Phase::Ended),
        PlatformInput::ModifiersChanged(_) => (Kind::ModifiersChanged, Phase::Moved),
        PlatformInput::MouseDown(_) => (Kind::PointerDown, Phase::Started),
        PlatformInput::MouseUp(_) => (Kind::PointerUp, Phase::Ended),
        PlatformInput::MouseMove(_)
        | PlatformInput::MouseExited(_)
        | PlatformInput::MousePressure(_) => (Kind::PointerMove, Phase::Moved),
        PlatformInput::ScrollWheel(event) => (Kind::Scroll, touch_phase(event.touch_phase)),
        PlatformInput::Magnify(event) => (Kind::Magnify, touch_phase(event.touch_phase)),
        PlatformInput::Rotate(event) => (Kind::Rotate, touch_phase(event.touch_phase)),
        PlatformInput::FileDrop(_) => (Kind::Other, Phase::None),
    }
}

#[cfg(feature = "frame-trace")]
fn record_native_frame_trace_input(
    native_event: Id,
    event: &PlatformInput,
    received_time_ns: u64,
) -> u64 {
    let routed_input_sequence_id = crate::frame_trace::current_appkit_input_sequence_id();
    if routed_input_sequence_id != 0 {
        return routed_input_sequence_id;
    }
    let physical_time_seconds: f64 = unsafe { msg_send![native_event, timestamp] };
    let physical_time_ns = crate::frame_trace::host_seconds_to_ns(physical_time_seconds);
    let (kind, phase) = frame_trace_input_metadata(event);
    crate::frame_trace::record_input(crate::frame_trace::FrameTraceInput {
        received_time_ns,
        physical_time_ns,
        kind,
        phase,
        native_event_type: 0,
        momentum_phase: 0,
        native_event_number: 0,
        parent_input_sequence_id: 0,
        flags: crate::frame_trace::FLAG_PHYSICAL_INPUT,
    })
}

extern "C" fn handle_key_event(this: &AnyObject, native_event: Id, key_equivalent: bool) -> Bool {
    #[cfg(feature = "frame-trace")]
    let received_time_ns = crate::frame_trace::monotonic_time_ns();
    let window_state = unsafe { get_window_state(this) };
    let mut lock = window_state.as_ref().lock();
    lock.arm_idle_wake();

    let window_height = lock.content_size().height;
    let event = unsafe { PlatformInput::from_native(native_event, Some(window_height)) };

    let Some(event) = event else {
        return Bool::NO;
    };

    #[cfg(feature = "frame-trace")]
    let frame_trace_input_sequence_id = {
        let input_sequence_id =
            record_native_frame_trace_input(native_event, &event, received_time_ns);
        crate::frame_trace::record_platform_input_delivery(input_sequence_id);
        input_sequence_id
    };
    #[cfg(feature = "frame-trace")]
    let _frame_trace_input_scope =
        crate::frame_trace::enter_current_appkit_input_sequence_id(frame_trace_input_sequence_id);

    let run_callback = |event: PlatformInput| -> Bool {
        let mut callback = window_state.as_ref().lock().event_callback.take();
        let handled = if let Some(callback) = callback.as_mut() {
            Bool::new(!callback(event).propagate)
        } else {
            Bool::NO
        };
        window_state.as_ref().lock().event_callback = callback;
        handled
    };

    match event {
        PlatformInput::KeyDown(key_down_event) => {
            if key_equivalent {
                lock.last_key_equivalent = Some(key_down_event.clone());
            } else if lock.last_key_equivalent.take().as_ref() == Some(&key_down_event) {
                return Bool::NO;
            }

            drop(lock);

            let is_composing =
                with_input_handler(this, |input_handler| input_handler.marked_text_range())
                    .flatten()
                    .is_some();

            if is_composing
                || (key_down_event.keystroke.key_char.is_none()
                    && !key_down_event.keystroke.modifiers.control
                    && !key_down_event.keystroke.modifiers.function
                    && !key_down_event.keystroke.modifiers.platform)
            {
                {
                    let mut lock = window_state.as_ref().lock();
                    lock.keystroke_for_do_command = Some(key_down_event.keystroke.clone());
                    lock.do_command_handled.take();
                    drop(lock);
                }

                let handled: Bool = unsafe {
                    let input_context: Id = msg_send![this, inputContext];
                    msg_send![input_context, handleEvent: native_event]
                };
                window_state.as_ref().lock().keystroke_for_do_command.take();
                if let Some(handled) = window_state.as_ref().lock().do_command_handled.take() {
                    return handled.to_objc();
                } else if handled.as_bool() {
                    return Bool::YES;
                }

                return run_callback(PlatformInput::KeyDown(key_down_event));
            }

            let handled = run_callback(PlatformInput::KeyDown(key_down_event.clone()));
            if handled.as_bool() {
                return Bool::YES;
            }

            if key_down_event.is_held
                && let Some(key_char) = key_down_event.keystroke.key_char.as_ref()
            {
                let handled = with_input_handler(this, |input_handler| {
                    if !input_handler.apple_press_and_hold_enabled() {
                        input_handler.replace_text_in_range(None, key_char);
                        return Bool::YES;
                    }
                    Bool::NO
                });
                if handled == Some(Bool::YES) {
                    return Bool::YES;
                }
            }

            if key_equivalent && key_down_event.keystroke.modifiers != Modifiers::function() {
                return Bool::NO;
            }

            unsafe {
                let input_context: Id = msg_send![this, inputContext];
                msg_send![input_context, handleEvent: native_event]
            }
        }

        PlatformInput::KeyUp(_) => {
            drop(lock);
            run_callback(event)
        }

        _ => Bool::NO,
    }
}

extern "C" fn handle_view_event(this: &AnyObject, _: Sel, native_event: Id) {
    #[cfg(feature = "frame-trace")]
    let received_time_ns = crate::frame_trace::monotonic_time_ns();
    let window_state = unsafe { get_window_state(this) };
    let weak_window_state = Arc::downgrade(&window_state);
    let mut lock = window_state.as_ref().lock();
    let window_height = lock.content_size().height;
    let event = unsafe { PlatformInput::from_native(native_event, Some(window_height)) };

    if let Some(mut event) = event {
        if matches!(event, PlatformInput::MouseMove(_)) {
            lock.cursor_visible.store(true, Ordering::Release);
        }
        lock.arm_idle_wake();
        #[cfg(feature = "frame-trace")]
        let frame_trace_input_sequence_id =
            record_native_frame_trace_input(native_event, &event, received_time_ns);
        #[cfg(not(feature = "frame-trace"))]
        let frame_trace_input_sequence_id = 0;
        #[cfg(feature = "frame-trace")]
        crate::frame_trace::record_platform_input_delivery(frame_trace_input_sequence_id);
        #[cfg(feature = "frame-trace")]
        let _frame_trace_input_scope = crate::frame_trace::enter_current_appkit_input_sequence_id(
            frame_trace_input_sequence_id,
        );
        match &mut event {
            PlatformInput::MouseDown(
                event @ MouseDownEvent {
                    button: MouseButton::Left,
                    modifiers: Modifiers { control: true, .. },
                    ..
                },
            ) => {
                // On mac, a ctrl-left click should be handled as a right click.
                *event = MouseDownEvent {
                    button: MouseButton::Right,
                    modifiers: Modifiers {
                        control: false,
                        ..event.modifiers
                    },
                    click_count: 1,
                    ..*event
                };
            }

            // Handles focusing click.
            PlatformInput::MouseDown(
                event @ MouseDownEvent {
                    button: MouseButton::Left,
                    ..
                },
            ) if (lock.first_mouse) => {
                *event = MouseDownEvent {
                    first_mouse: true,
                    ..*event
                };
                lock.first_mouse = false;
            }

            // Because we map a ctrl-left_down to a right_down -> right_up let's ignore
            // the ctrl-left_up to avoid having a mismatch in button down/up events if the
            // user is still holding ctrl when releasing the left mouse button
            PlatformInput::MouseUp(
                event @ MouseUpEvent {
                    button: MouseButton::Left,
                    modifiers: Modifiers { control: true, .. },
                    ..
                },
            ) => {
                *event = MouseUpEvent {
                    button: MouseButton::Right,
                    modifiers: Modifiers {
                        control: false,
                        ..event.modifiers
                    },
                    click_count: 1,
                    ..*event
                };
            }

            _ => {}
        };

        match &event {
            PlatformInput::MouseDown(_) => {
                drop(lock);
                unsafe {
                    let input_context: Id = msg_send![this, inputContext];
                    let _: bool = msg_send![input_context, handleEvent: native_event];
                }
                lock = window_state.as_ref().lock();
            }
            PlatformInput::MouseMove(
                event @ MouseMoveEvent {
                    pressed_button: Some(_),
                    ..
                },
            ) => {
                // Synthetic drag is used for selecting long buffer contents while buffer is being scrolled.
                // External file drag and drop is able to emit its own synthetic mouse events which will conflict
                // with these ones.
                if !lock.external_files_dragged {
                    lock.synthetic_drag_counter += 1;
                    let executor = lock.executor.clone();
                    executor
                        .spawn(synthetic_drag(
                            weak_window_state,
                            lock.synthetic_drag_counter,
                            event.clone(),
                            frame_trace_input_sequence_id,
                        ))
                        .detach();
                }
            }

            PlatformInput::MouseUp(MouseUpEvent { .. }) => {
                lock.synthetic_drag_counter += 1;
            }

            PlatformInput::ModifiersChanged(ModifiersChangedEvent {
                modifiers,
                capslock,
            }) => {
                // Only raise modifiers changed event when they have actually changed
                if let Some(PlatformInput::ModifiersChanged(ModifiersChangedEvent {
                    modifiers: prev_modifiers,
                    capslock: prev_capslock,
                })) = &lock.previous_modifiers_changed_event
                    && prev_modifiers == modifiers
                    && prev_capslock == capslock
                {
                    return;
                }

                lock.previous_modifiers_changed_event = Some(event.clone());
            }

            _ => {}
        }

        if let Some(mut callback) = lock.event_callback.take() {
            drop(lock);
            callback(event);
            window_state.lock().event_callback = Some(callback);
        }
    }
}

extern "C" fn window_did_change_occlusion_state(this: &AnyObject, _: Sel, _: Id) {
    let window_state = unsafe { get_window_state(this) };
    let lock = &mut *window_state.lock();
    lock.awaiting_initial_occlusion = false;
    unsafe {
        let occlusion_state: NSWindowOcclusionState = msg_send![lock.native_window, occlusionState];
        if occlusion_state.contains(NSWindowOcclusionState::Visible) {
            lock.move_traffic_light();
            lock.start_display_link();
        } else {
            lock.stop_display_link();
        }
    }
}

extern "C" fn window_did_resize(this: &AnyObject, _: Sel, _: Id) {
    let window_state = unsafe { get_window_state(this) };
    window_state.as_ref().lock().move_traffic_light();
}

extern "C" fn window_will_start_live_resize(this: &AnyObject, _: Sel, _: Id) {
    let window_state = unsafe { get_window_state(this) };
    let mut lock = window_state.lock();
    if lock.closed.load(Ordering::Acquire) {
        return;
    }
    lock.in_live_resize = true;
    lock.display_layer_requested_present = false;
    lock.stop_display_link();
    #[cfg(not(feature = "macos-blade"))]
    lock.renderer.set_presents_with_transaction(true);
}

extern "C" fn window_did_end_live_resize(this: &AnyObject, _: Sel, _: Id) {
    let window_state = unsafe { get_window_state(this) };
    let mut lock = window_state.lock();
    if !lock.in_live_resize {
        return;
    }
    lock.in_live_resize = false;
    #[cfg(not(feature = "macos-blade"))]
    {
        // Переход `true -> false` в `MetalRenderer` одновременно возвращает асинхронный
        // показ, праймит `DrawablePrefetcher` и сжимает лишний запас промежуточных текстур.
        lock.renderer.set_presents_with_transaction(false);
        lock.frame_waits_for_drawable = false;
    }
    #[cfg(feature = "frame-trace")]
    {
        lock.last_requested_trace_display_tick = None;
    }
    if !lock.closed.load(Ordering::Acquire) {
        lock.start_display_link();
    }
}

extern "C" fn window_will_enter_fullscreen(this: &AnyObject, _: Sel, _: Id) {
    let window_state = unsafe { get_window_state(this) };
    let mut lock = window_state.as_ref().lock();
    lock.fullscreen_restore_bounds = lock.bounds();
    lock.restore_traffic_light();

    let min_version = NSOperatingSystemVersion {
        majorVersion: 15,
        minorVersion: 3,
        patchVersion: 0,
    };

    if is_macos_version_at_least(min_version) {
        unsafe {
            let _: () = msg_send![lock.native_window, setTitlebarAppearsTransparent: Bool::NO];
        }
    }
}

extern "C" fn window_will_exit_fullscreen(this: &AnyObject, _: Sel, _: Id) {
    let window_state = unsafe { get_window_state(this) };
    let lock = window_state.as_ref().lock();

    let min_version = NSOperatingSystemVersion {
        majorVersion: 15,
        minorVersion: 3,
        patchVersion: 0,
    };

    if is_macos_version_at_least(min_version) && lock.transparent_titlebar {
        unsafe {
            let _: () = msg_send![lock.native_window, setTitlebarAppearsTransparent: Bool::YES];
        }
    }
}

extern "C" fn window_did_exit_fullscreen(this: &AnyObject, _: Sel, _: Id) {
    let window_state = unsafe { get_window_state(this) };
    window_state.as_ref().lock().move_traffic_light();
}

pub(crate) fn is_macos_version_at_least(version: NSOperatingSystemVersion) -> bool {
    NSProcessInfo::processInfo().isOperatingSystemAtLeastVersion(version)
}

extern "C" fn window_did_move(this: &AnyObject, _: Sel, _: Id) {
    let window_state = unsafe { get_window_state(this) };
    let mut lock = window_state.as_ref().lock();
    if let Some(mut callback) = lock.moved_callback.take() {
        drop(lock);
        callback();
        window_state.lock().moved_callback = Some(callback);
    }
}

// Update the window scale factor and drawable size, and call the resize callback if any.
fn update_window_scale_factor(window_state: &Arc<Mutex<MacWindowState>>) {
    let mut lock = window_state.as_ref().lock();
    let scale_factor = lock.scale_factor();
    let size = lock.content_size();
    let drawable_size = size.to_device_pixels(scale_factor);
    unsafe {
        let layer = lock.renderer.layer_ptr() as Id;
        let _: () = msg_send![layer, setContentsScale: scale_factor as f64];
    }

    lock.renderer.update_drawable_size(drawable_size);

    if let Some(mut callback) = lock.resize_callback.take() {
        let content_size = lock.content_size();
        let scale_factor = lock.scale_factor();
        drop(lock);
        callback(content_size, scale_factor);
        window_state.as_ref().lock().resize_callback = Some(callback);
    };
}

extern "C" fn window_did_change_screen(this: &AnyObject, _: Sel, _: Id) {
    let window_state = unsafe { get_window_state(this) };
    let mut lock = window_state.as_ref().lock();
    lock.start_display_link();
    drop(lock);
    update_window_scale_factor(&window_state);
}

extern "C" fn window_did_change_key_status(this: &AnyObject, selector: Sel, _: Id) {
    let window_state = unsafe { get_window_state(this) };
    let lock = window_state.lock();
    let is_active: bool = unsafe { msg_send![lock.native_window, isKeyWindow] };

    if selector == sel!(windowDidBecomeKey:) && !is_active {
        let native_window = lock.native_window;
        drop(lock);
        unsafe {
            let _: () = msg_send![native_window, resignKeyWindow];
        }
        return;
    }

    let executor = lock.executor.clone();
    let accessibility = lock.accessibility.upgrade();
    drop(lock);
    if let Some(accessibility) = accessibility {
        accessibility.set_window_focus(is_active);
    }

    if selector == sel!(windowDidBecomeKey:) && is_active {
        let window_state = unsafe { get_window_state(this) };
        let mut lock = window_state.lock();

        if lock.activated_least_once {
            // Синхронный кадр с `presentsWithTransaction` нужен только при переключении
            // нативных вкладок macOS, где AppKit меняет слои окон внутри CATransaction.
            // При обычной смене фокуса геометрия окна не меняется, и `activate_callback`
            // обновит кадр штатно по DisplayLink без остановки `CVDisplayLink` и ожидания GPU.
            if lock.has_multiple_native_tabs() && !lock.in_live_resize {
                if let Some(mut callback) = lock.request_frame_callback.take() {
                    #[cfg(not(feature = "macos-blade"))]
                    lock.renderer.set_presents_with_transaction(true);
                    lock.stop_display_link();
                    drop(lock);
                    callback(Default::default());

                    let mut lock = window_state.lock();
                    if !lock.closed.load(Ordering::Acquire) {
                        lock.request_frame_callback = Some(callback);
                        if !lock.in_live_resize {
                            #[cfg(not(feature = "macos-blade"))]
                            lock.renderer.set_presents_with_transaction(false);
                            lock.start_display_link();
                        }
                    }
                }
            } else if !lock.closed.load(Ordering::Acquire) {
                lock.start_display_link();
            }
        } else {
            lock.activated_least_once = true;
        }
    }

    executor
        .spawn(async move {
            let mut lock = window_state.as_ref().lock();
            if is_active {
                lock.move_traffic_light();
            }

            if let Some(mut callback) = lock.activate_callback.take() {
                drop(lock);
                callback(is_active);
                window_state.lock().activate_callback = Some(callback);
            };
        })
        .detach();
}

extern "C" fn window_should_close(this: &AnyObject, _: Sel, _: Id) -> Bool {
    let window_state = unsafe { get_window_state(this) };
    let mut lock = window_state.as_ref().lock();
    if let Some(mut callback) = lock.should_close_callback.take() {
        drop(lock);
        let should_close = callback();
        window_state.lock().should_close_callback = Some(callback);
        should_close.to_objc()
    } else {
        Bool::YES
    }
}

extern "C" fn close_window(this: &AnyObject, _: Sel) {
    unsafe {
        let (close_callback, simple_fullscreen_state) = {
            let window_state = get_window_state(this);
            let mut lock = window_state.as_ref().lock();
            lock.closed.store(true, Ordering::Release);
            lock.in_live_resize = false;
            lock.display_layer_requested_present = false;
            lock.pending_resize = None;
            lock.stop_display_link();
            lock.request_frame_callback = None;
            (
                lock.close_callback.take(),
                lock.simple_fullscreen_state.take(),
            )
        };

        if simple_fullscreen_state.is_some() {
            pop_simple_fullscreen_presentation_options();
        }

        if let Some(callback) = close_callback {
            callback();
        }

        let _: () = msg_send![super(this, class!(NSWindow)), close];
    }
}

extern "C" fn make_backing_layer(this: &AnyObject, _: Sel) -> Id {
    let window_state = unsafe { get_window_state(this) };
    let window_state = window_state.as_ref().lock();
    window_state.renderer.layer_ptr() as Id
}

extern "C" fn view_did_change_backing_properties(this: &AnyObject, _: Sel) {
    let window_state = unsafe { get_window_state(this) };
    update_window_scale_factor(&window_state);
}

extern "C" fn set_frame_size(this: &AnyObject, _: Sel, size: NSSize) {
    let window_state = unsafe { get_window_state(this) };
    let mut lock = window_state.as_ref().lock();

    let new_size = Size::<Pixels>::from(size);
    let old_size = unsafe {
        let old_frame: NSRect = msg_send![this, frame];
        Size::<Pixels>::from(old_frame.size)
    };

    if old_size == new_size {
        return;
    }

    unsafe {
        let _: () = msg_send![super(this, class!(NSView)), setFrameSize: size];
    }

    let scale_factor = lock.scale_factor();
    let drawable_size = new_size.to_device_pixels(scale_factor);
    lock.renderer.update_drawable_size(drawable_size);

    if let Some(mut callback) = lock.resize_callback.take() {
        let content_size = lock.content_size();
        let scale_factor = lock.scale_factor();
        drop(lock);
        callback(content_size, scale_factor);
        window_state.lock().resize_callback = Some(callback);
    };
}

extern "C" fn display_layer(this: &AnyObject, _: Sel, _: Id) {
    let window_state = unsafe { get_window_state(this) };
    let mut lock = window_state.lock();
    let closed = lock.closed.load(Ordering::Acquire);
    let has_callback = lock.request_frame_callback.is_some();
    let display_link_running = lock
        .frame_source
        .as_ref()
        .is_some_and(WindowFrameSource::is_running);
    let appkit_in_live_resize = if closed || lock.in_live_resize {
        false
    } else {
        unsafe { msg_send![lock.native_window, inLiveResize] }
    };

    match display_layer_action(
        closed,
        has_callback,
        lock.in_live_resize,
        appkit_in_live_resize,
        display_link_running,
    ) {
        DisplayLayerAction::Ignore => {}
        DisplayLayerAction::MarkMissed => {
            lock.missed_display_layer = true;
        }
        DisplayLayerAction::DrawSyncInLiveResize => {
            if let Some(mut callback) = lock.request_frame_callback.take() {
                drop(lock);
                callback(Default::default());

                let mut lock = window_state.lock();
                if !lock.closed.load(Ordering::Acquire) {
                    lock.request_frame_callback = Some(callback);
                }
            }
        }
        DisplayLayerAction::DrawSyncOneShot => {
            if let Some(mut callback) = lock.request_frame_callback.take() {
                #[cfg(not(feature = "macos-blade"))]
                lock.renderer.set_presents_with_transaction(true);
                lock.stop_display_link();
                drop(lock);
                callback(Default::default());

                let mut lock = window_state.lock();
                if !lock.closed.load(Ordering::Acquire) {
                    lock.request_frame_callback = Some(callback);
                    if !lock.in_live_resize {
                        #[cfg(not(feature = "macos-blade"))]
                        lock.renderer.set_presents_with_transaction(false);
                        lock.start_display_link();
                    }
                }
            }
        }
        DisplayLayerAction::DeferToDisplayLink => {
            // При программном `setContentSize:` и работающем DisplayLink не переключаем
            // `presentsWithTransaction` и не перезапускаем `CVDisplayLink`: ближайший такт
            // `step()` отрисует окно асинхронно без потери ритма 120 Гц.
            lock.display_layer_requested_present = true;
        }
    }
}

extern "C" fn step(view: *mut c_void) {
    let view = view as Id;
    let window_state = unsafe { get_window_state(&*view) };
    let mut lock = window_state.lock();
    if !lock
        .frame_source
        .as_ref()
        .is_some_and(WindowFrameSource::is_running)
    {
        return;
    }

    #[cfg(feature = "frame-trace")]
    let mut trace_display_tick = lock
        .frame_source
        .as_mut()
        .and_then(WindowFrameSource::take_trace_delivery);
    #[cfg(feature = "frame-trace")]
    if let Some(tick) = trace_display_tick {
        crate::frame_trace::record_display_link_delivery(tick);
    }

    #[cfg(not(feature = "macos-blade"))]
    lock.renderer.update_raster_compositor_transforms();

    if let Some(idle_wake_link) = lock.idle_wake_link.as_mut() {
        idle_wake_link.expire(std::time::Instant::now());
    }

    #[cfg(not(feature = "macos-blade"))]
    if !lock.renderer.root_drawable_ready_for_frame() {
        lock.frame_waits_for_drawable = true;
        #[cfg(feature = "frame-trace")]
        if trace_display_tick.is_some() {
            lock.last_requested_trace_display_tick = trace_display_tick;
        }
        return;
    }
    #[cfg(not(feature = "macos-blade"))]
    #[cfg_attr(not(feature = "frame-trace"), allow(unused_variables))]
    let waited_for_drawable = mem::take(&mut lock.frame_waits_for_drawable);
    #[cfg(feature = "macos-blade")]
    #[allow(unused_variables)]
    let waited_for_drawable = false;

    let display_layer_requested_present = mem::take(&mut lock.display_layer_requested_present);
    #[cfg(not(feature = "macos-blade"))]
    let deferred_presentation = lock.renderer.take_deferred_presentation();
    #[cfg(feature = "macos-blade")]
    #[allow(unused_variables)]
    let deferred_presentation = false;
    #[cfg(not(feature = "macos-blade"))]
    let require_presentation = lock.renderer.take_dropped_latest_frame()
        | deferred_presentation
        | display_layer_requested_present;
    #[cfg(feature = "macos-blade")]
    let require_presentation = display_layer_requested_present;
    #[cfg(not(feature = "macos-blade"))]
    let presentation_would_block = lock.renderer.root_presentation_would_block();
    #[cfg(feature = "macos-blade")]
    let presentation_would_block = false;

    #[cfg(feature = "frame-trace")]
    {
        if (deferred_presentation || waited_for_drawable) && trace_display_tick.is_none() {
            trace_display_tick = lock.last_requested_trace_display_tick;
        }
        lock.last_requested_trace_display_tick = trace_display_tick;
    }

    if let Some(mut callback) = lock.request_frame_callback.take() {
        drop(lock);
        #[cfg(feature = "frame-trace")]
        callback(RequestFrameOptions {
            require_presentation,
            presentation_would_block,
            trace_display_tick,
            ..Default::default()
        });
        #[cfg(not(feature = "frame-trace"))]
        callback(RequestFrameOptions {
            require_presentation,
            presentation_would_block,
            ..Default::default()
        });
        let mut lock = window_state.lock();
        if !lock.closed.load(Ordering::Acquire) {
            lock.request_frame_callback = Some(callback);
        }
    }
}

extern "C" fn valid_attributes_for_marked_text(_: &AnyObject, _: Sel) -> Id {
    unsafe { msg_send![class!(NSArray), array] }
}

extern "C" fn has_marked_text(this: &AnyObject, _: Sel) -> Bool {
    let has_marked_text_result =
        with_input_handler(this, |input_handler| input_handler.marked_text_range()).flatten();

    has_marked_text_result.is_some().to_objc()
}

extern "C" fn marked_range(this: &AnyObject, _: Sel) -> NSRange {
    let marked_range_result =
        with_input_handler(this, |input_handler| input_handler.marked_text_range()).flatten();

    marked_range_result.map_or(NSRange::invalid(), NSRange::from_range)
}

extern "C" fn selected_range(this: &AnyObject, _: Sel) -> NSRange {
    let selected_range_result = with_input_handler(this, |input_handler| {
        input_handler.selected_text_range(false)
    })
    .flatten();

    selected_range_result.map_or(NSRange::invalid(), |selection| {
        NSRange::from_range(selection.range)
    })
}

extern "C" fn first_rect_for_character_range(
    this: &AnyObject,
    _: Sel,
    range: NSRange,
    _: Id,
) -> NSRect {
    let frame = get_frame(this);
    with_input_handler(this, |input_handler| {
        input_handler.bounds_for_range(range.to_range()?)
    })
    .flatten()
    .map_or(
        NSRect::new(NSPoint::new(0., 0.), NSSize::new(0., 0.)),
        |bounds| {
            NSRect::new(
                NSPoint::new(
                    frame.origin.x + bounds.origin.x.0 as f64,
                    frame.origin.y + frame.size.height
                        - bounds.origin.y.0 as f64
                        - bounds.size.height.0 as f64,
                ),
                NSSize::new(bounds.size.width.0 as f64, bounds.size.height.0 as f64),
            )
        },
    )
}

fn get_frame(this: &AnyObject) -> NSRect {
    unsafe {
        let state = get_window_state(this);
        let lock = state.lock();
        let mut frame: NSRect = msg_send![lock.native_window, frame];
        let content_layout_rect: NSRect = msg_send![lock.native_window, contentLayoutRect];
        let style_mask: NSWindowStyleMask = msg_send![lock.native_window, styleMask];
        if !style_mask.contains(NSWindowStyleMask::FullSizeContentView) {
            frame.origin.y -= frame.size.height - content_layout_rect.size.height;
        }
        frame
    }
}

extern "C" fn insert_text(this: &AnyObject, _: Sel, text: Id, replacement_range: NSRange) {
    unsafe {
        let is_attributed_string: bool = msg_send![text, isKindOfClass: class!(NSAttributedString)];
        let text: Id = if is_attributed_string {
            msg_send![text, string]
        } else {
            text
        };

        let text = text.to_str();
        let replacement_range = replacement_range.to_range();
        with_input_handler(this, |input_handler| {
            input_handler.replace_text_in_range(replacement_range, text)
        });
    }
}

extern "C" fn set_marked_text(
    this: &AnyObject,
    _: Sel,
    text: Id,
    selected_range: NSRange,
    replacement_range: NSRange,
) {
    unsafe {
        let is_attributed_string: bool = msg_send![text, isKindOfClass: class!(NSAttributedString)];
        let text: Id = if is_attributed_string {
            msg_send![text, string]
        } else {
            text
        };
        let selected_range = selected_range.to_range();
        let replacement_range = replacement_range.to_range();
        let text = text.to_str();
        with_input_handler(this, |input_handler| {
            input_handler.replace_and_mark_text_in_range(replacement_range, text, selected_range)
        });
    }
}
extern "C" fn unmark_text(this: &AnyObject, _: Sel) {
    with_input_handler(this, |input_handler| input_handler.unmark_text());
}

extern "C" fn attributed_substring_for_proposed_range(
    this: &AnyObject,
    _: Sel,
    range: NSRange,
    actual_range: *mut c_void,
) -> Id {
    with_input_handler(this, |input_handler| {
        let range = range.to_range()?;
        if range.is_empty() {
            return None;
        }
        let mut adjusted: Option<Range<usize>> = None;

        let selected_text = input_handler.text_for_range(range.clone(), &mut adjusted)?;
        if let Some(adjusted) = adjusted
            && adjusted != range
        {
            unsafe { (actual_range as *mut NSRange).write(NSRange::from_range(adjusted)) };
        }
        unsafe {
            let string: Id = msg_send![class!(NSAttributedString), alloc];
            let text = ns_string(&selected_text);
            let string: Id = msg_send![string, initWithString: &*text];
            let string: Id = msg_send![string, autorelease];
            Some(string)
        }
    })
    .flatten()
    .unwrap_or(NIL)
}

// We ignore which selector it asks us to do because the user may have
// bound the shortcut to something else.
extern "C" fn do_command_by_selector(this: &AnyObject, _: Sel, _: Sel) {
    let state = unsafe { get_window_state(this) };
    let mut lock = state.as_ref().lock();
    let keystroke = lock.keystroke_for_do_command.take();
    let mut event_callback = lock.event_callback.take();
    drop(lock);

    if let Some((keystroke, callback)) = keystroke.zip(event_callback.as_mut()) {
        let handled = (callback)(PlatformInput::KeyDown(KeyDownEvent {
            keystroke,
            is_held: false,
            prefer_character_input: false,
        }));
        state.as_ref().lock().do_command_handled = Some(!handled.propagate);
    }

    state.as_ref().lock().event_callback = event_callback;
}

extern "C" fn view_did_change_effective_appearance(this: &AnyObject, _: Sel) {
    unsafe {
        let state = get_window_state(this);
        let appearance_changed_callback = {
            let mut lock = state.as_ref().lock();
            lock.appearance_changed_callback.take()
        };
        if let Some(mut callback) = appearance_changed_callback {
            callback();
            state.lock().appearance_changed_callback = Some(callback);
        }

        // AppKit может заново разложить стандартные кнопки заголовка при смене темы.
        state.lock().move_traffic_light();
    }
}

extern "C" fn accepts_first_mouse(this: &AnyObject, _: Sel, _: Id) -> Bool {
    let window_state = unsafe { get_window_state(this) };
    let mut lock = window_state.as_ref().lock();
    lock.first_mouse = true;
    Bool::YES
}

extern "C" fn opaque_rect_for_window_move_when_in_titlebar(this: &AnyObject, _: Sel) -> NSRect {
    let zero_rect = NSRect::new(NSPoint::new(0., 0.), NSSize::new(0., 0.));
    let window_state = unsafe { get_window_state(this) };
    let app_owns_titlebar_drag = window_state.as_ref().lock().app_owns_titlebar_drag;
    if app_owns_titlebar_drag {
        unsafe { msg_send![this, bounds] }
    } else {
        zero_rect
    }
}

extern "C" fn character_index_for_point(this: &AnyObject, _: Sel, position: NSPoint) -> NSUInteger {
    let position = screen_point_to_gpui_point(this, position);
    with_input_handler(this, |input_handler| {
        input_handler.character_index_for_point(position)
    })
    .flatten()
    .unwrap_or(NSNotFound as NSUInteger)
}

fn screen_point_to_gpui_point(this: &AnyObject, position: NSPoint) -> Point<Pixels> {
    let frame = get_frame(this);
    let window_x = position.x - frame.origin.x;
    let window_y = frame.size.height - (position.y - frame.origin.y);

    point(px(window_x as f32), px(window_y as f32))
}

extern "C" fn dragging_entered(this: &AnyObject, _: Sel, dragging_info: Id) -> NSDragOperation {
    let window_state = unsafe { get_window_state(this) };
    let position = drag_event_position(&window_state, dragging_info);
    let paths = external_paths_from_event(dragging_info);
    if let Some(event) = paths.map(|paths| FileDropEvent::Entered { position, paths })
        && send_file_drop_event(window_state, event)
    {
        return NSDragOperationCopy;
    }
    NSDragOperationNone
}

extern "C" fn dragging_updated(this: &AnyObject, _: Sel, dragging_info: Id) -> NSDragOperation {
    let window_state = unsafe { get_window_state(this) };
    let position = drag_event_position(&window_state, dragging_info);
    if send_file_drop_event(window_state, FileDropEvent::Pending { position }) {
        NSDragOperationCopy
    } else {
        NSDragOperationNone
    }
}

extern "C" fn dragging_exited(this: &AnyObject, _: Sel, _: Id) {
    let window_state = unsafe { get_window_state(this) };
    send_file_drop_event(window_state, FileDropEvent::Exited);
}

extern "C" fn perform_drag_operation(this: &AnyObject, _: Sel, dragging_info: Id) -> Bool {
    let window_state = unsafe { get_window_state(this) };
    let position = drag_event_position(&window_state, dragging_info);
    send_file_drop_event(window_state, FileDropEvent::Submit { position }).to_objc()
}

fn external_paths_from_event(dragging_info: Id) -> Option<ExternalPaths> {
    let mut paths = SmallVec::new();
    let pasteboard: Id = unsafe { msg_send![dragging_info, draggingPasteboard] };
    #[allow(deprecated)]
    let filenames: Id =
        unsafe { msg_send![pasteboard, propertyListForType: NSFilenamesPboardType] };
    if filenames == NIL {
        return None;
    }
    let count: NSUInteger = unsafe { msg_send![filenames, count] };
    for i in 0..count {
        let path = unsafe {
            let file: Id = msg_send![filenames, objectAtIndex: i];
            let f: *const std::os::raw::c_char = msg_send![file, UTF8String];
            CStr::from_ptr(f).to_string_lossy().into_owned()
        };
        paths.push(PathBuf::from(path))
    }
    Some(ExternalPaths(paths))
}

extern "C" fn conclude_drag_operation(this: &AnyObject, _: Sel, _: Id) {
    let window_state = unsafe { get_window_state(this) };
    send_file_drop_event(window_state, FileDropEvent::Exited);
}

async fn synthetic_drag(
    window_state: Weak<Mutex<MacWindowState>>,
    drag_id: usize,
    event: MouseMoveEvent,
    _parent_input_sequence_id: u64,
) {
    loop {
        Timer::after(Duration::from_millis(16)).await;
        if let Some(window_state) = window_state.upgrade() {
            let mut lock = window_state.lock();
            if lock.synthetic_drag_counter == drag_id {
                if let Some(mut callback) = lock.event_callback.take() {
                    drop(lock);
                    #[cfg(feature = "frame-trace")]
                    let _frame_trace_input_scope = {
                        let received_time_ns = crate::frame_trace::monotonic_time_ns();
                        let input_sequence_id =
                            crate::frame_trace::record_input(crate::frame_trace::FrameTraceInput {
                                received_time_ns,
                                physical_time_ns: 0,
                                kind: crate::frame_trace::FrameTraceInputKind::PointerMove,
                                phase: crate::frame_trace::FrameTraceInputPhase::Moved,
                                native_event_type: 0,
                                momentum_phase: 0,
                                native_event_number: 0,
                                parent_input_sequence_id: _parent_input_sequence_id,
                                flags: crate::frame_trace::FLAG_SYNTHETIC_INPUT,
                            });
                        crate::frame_trace::record_platform_input_delivery(input_sequence_id);
                        crate::frame_trace::enter_current_appkit_input_sequence_id(
                            input_sequence_id,
                        )
                    };
                    callback(PlatformInput::MouseMove(event.clone()));
                    window_state.lock().event_callback = Some(callback);
                }
            } else {
                break;
            }
        }
    }
}

fn send_file_drop_event(
    window_state: Arc<Mutex<MacWindowState>>,
    file_drop_event: FileDropEvent,
) -> bool {
    let external_files_dragged = match file_drop_event {
        FileDropEvent::Entered { .. } => Some(true),
        FileDropEvent::Exited => Some(false),
        _ => None,
    };

    let mut lock = window_state.lock();
    if let Some(mut callback) = lock.event_callback.take() {
        drop(lock);
        callback(PlatformInput::FileDrop(file_drop_event));
        let mut lock = window_state.lock();
        lock.event_callback = Some(callback);
        if let Some(external_files_dragged) = external_files_dragged {
            lock.external_files_dragged = external_files_dragged;
        }
        true
    } else {
        if let Some(false) = external_files_dragged {
            lock.external_files_dragged = false;
        }
        false
    }
}

fn drag_event_position(window_state: &Mutex<MacWindowState>, dragging_info: Id) -> Point<Pixels> {
    let drag_location: NSPoint = unsafe { msg_send![dragging_info, draggingLocation] };
    convert_mouse_position(drag_location, window_state.lock().content_size().height)
}

fn with_input_handler<F, R>(window: &AnyObject, f: F) -> Option<R>
where
    F: FnOnce(&mut PlatformInputHandler) -> R,
{
    let window_state = unsafe { get_window_state(window) };
    let mut lock = window_state.as_ref().lock();
    if let Some(mut input_handler) = lock.input_handler.take() {
        drop(lock);
        let result = f(&mut input_handler);
        window_state.lock().input_handler = Some(input_handler);
        Some(result)
    } else {
        None
    }
}

unsafe fn display_id_for_screen(screen: Id) -> Option<CGDirectDisplayID> {
    if screen.is_null() {
        return None;
    }
    unsafe {
        let device_description: Id = msg_send![screen, deviceDescription];
        let screen_number_key = NSString::from_str("NSScreenNumber");
        let screen_number: Id = msg_send![device_description, objectForKey: &*screen_number_key];
        if screen_number.is_null() {
            return None;
        }
        let screen_number: NSUInteger = msg_send![screen_number, unsignedIntegerValue];
        Some(screen_number as CGDirectDisplayID)
    }
}

extern "C" fn blurred_view_init_with_frame(this: &AnyObject, _: Sel, frame: NSRect) -> Id {
    unsafe {
        let view: Id = msg_send![super(this, class!(NSVisualEffectView)), initWithFrame: frame];
        // Use a colorless semantic material. The default value `AppearanceBased`, though not
        // manually set, is deprecated.
        let _: () = msg_send![view, setMaterial: NSVisualEffectMaterial::Selection];
        let _: () = msg_send![view, setState: NSVisualEffectState::Active];
        view
    }
}

extern "C" fn blurred_view_update_layer(this: &AnyObject, _: Sel) {
    unsafe {
        let _: () = msg_send![super(this, class!(NSVisualEffectView)), updateLayer];
        let layer: Id = msg_send![this, layer];
        if !layer.is_null() {
            remove_layer_background(layer);
        }
    }
}

unsafe fn remove_layer_background(layer: Id) {
    unsafe {
        let _: () = msg_send![layer, setBackgroundColor: NIL];

        let class_name: Id = msg_send![layer, className];
        let chameleon = ns_string("CAChameleonLayer");
        let is_chameleon: bool = msg_send![class_name, isEqualToString: &*chameleon];
        if is_chameleon {
            // Remove the desktop tinting effect.
            let _: () = msg_send![layer, setHidden: Bool::YES];
            return;
        }

        let filters: Id = msg_send![layer, filters];
        if !filters.is_null() {
            // Remove the increased saturation.
            // The effect of a `CAFilter` or `CIFilter` is determined by its name, and the
            // `description` reflects its name and some parameters. Currently `NSVisualEffectView`
            // uses a `CAFilter` named "colorSaturate". If one day they switch to `CIFilter`, the
            // `description` will still contain "Saturat" ("... inputSaturation = ...").
            let test_string = ns_string("Saturat");
            let count: NSUInteger = msg_send![filters, count];
            for i in 0..count {
                let filter: Id = msg_send![filters, objectAtIndex: i];
                let description: Id = msg_send![filter, description];
                let hit: bool = msg_send![description, containsString: &*test_string];
                if !hit {
                    continue;
                }

                let all_indices = NSRange {
                    location: 0,
                    length: count,
                };
                let indices: Id = msg_send![class!(NSMutableIndexSet), indexSet];
                let _: () = msg_send![indices, addIndexesInRange: all_indices];
                let _: () = msg_send![indices, removeIndex: i];
                let filtered: Id = msg_send![filters, objectsAtIndexes: indices];
                let _: () = msg_send![layer, setFilters: filtered];
                break;
            }
        }

        let sublayers: Id = msg_send![layer, sublayers];
        if !sublayers.is_null() {
            let count: NSUInteger = msg_send![sublayers, count];
            for i in 0..count {
                let sublayer: Id = msg_send![sublayers, objectAtIndex: i];
                remove_layer_background(sublayer);
            }
        }
    }
}

extern "C" fn add_titlebar_accessory_view_controller(
    this: &AnyObject,
    _: Sel,
    view_controller: Id,
) {
    unsafe {
        let _: () = msg_send![super(this, class!(NSWindow)), addTitlebarAccessoryViewController: view_controller];

        // Hide the native tab bar and set its height to 0, since we render our own.
        let accessory_view: Id = msg_send![view_controller, view];
        let _: () = msg_send![accessory_view, setHidden: Bool::YES];
        let mut frame: NSRect = msg_send![accessory_view, frame];
        frame.size.height = 0.0;
        let _: () = msg_send![accessory_view, setFrame: frame];
    }
}

extern "C" fn move_tab_to_new_window(this: &AnyObject, _: Sel, _: Id) {
    unsafe {
        let _: () = msg_send![super(this, class!(NSWindow)), moveTabToNewWindow: NIL];

        let window_state = get_window_state(this);
        let mut lock = window_state.as_ref().lock();
        if let Some(mut callback) = lock.move_tab_to_new_window_callback.take() {
            drop(lock);
            callback();
            window_state.lock().move_tab_to_new_window_callback = Some(callback);
        }
    }
}

extern "C" fn merge_all_windows(this: &AnyObject, _: Sel, _: Id) {
    unsafe {
        let _: () = msg_send![super(this, class!(NSWindow)), mergeAllWindows: NIL];

        let window_state = get_window_state(this);
        let mut lock = window_state.as_ref().lock();
        if let Some(mut callback) = lock.merge_all_windows_callback.take() {
            drop(lock);
            callback();
            window_state.lock().merge_all_windows_callback = Some(callback);
        }
    }
}

extern "C" fn select_next_tab(this: &AnyObject, _sel: Sel, _id: Id) {
    let window_state = unsafe { get_window_state(this) };
    let mut lock = window_state.as_ref().lock();
    if let Some(mut callback) = lock.select_next_tab_callback.take() {
        drop(lock);
        callback();
        window_state.lock().select_next_tab_callback = Some(callback);
    }
}

extern "C" fn select_previous_tab(this: &AnyObject, _sel: Sel, _id: Id) {
    let window_state = unsafe { get_window_state(this) };
    let mut lock = window_state.as_ref().lock();
    if let Some(mut callback) = lock.select_previous_tab_callback.take() {
        drop(lock);
        callback();
        window_state.lock().select_previous_tab_callback = Some(callback);
    }
}

extern "C" fn toggle_tab_bar(this: &AnyObject, _sel: Sel, _id: Id) {
    unsafe {
        let _: () = msg_send![super(this, class!(NSWindow)), toggleTabBar: NIL];

        let window_state = get_window_state(this);
        let mut lock = window_state.as_ref().lock();
        lock.move_traffic_light();

        if let Some(mut callback) = lock.toggle_tab_bar_callback.take() {
            drop(lock);
            callback();
            window_state.lock().toggle_tab_bar_callback = Some(callback);
        }
    }
}

fn should_start_display_link(
    closed: bool,
    in_live_resize: bool,
    occlusion_visible: bool,
    awaiting_initial_occlusion: bool,
    window_visible: bool,
    window_miniaturized: bool,
) -> bool {
    if closed || in_live_resize {
        return false;
    }
    occlusion_visible || (awaiting_initial_occlusion && window_visible && !window_miniaturized)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisplayLayerAction {
    Ignore,
    MarkMissed,
    DrawSyncInLiveResize,
    DrawSyncOneShot,
    DeferToDisplayLink,
}

fn display_layer_action(
    closed: bool,
    has_callback: bool,
    in_live_resize: bool,
    appkit_in_live_resize: bool,
    display_link_running: bool,
) -> DisplayLayerAction {
    if closed {
        return DisplayLayerAction::Ignore;
    }
    if !has_callback {
        return DisplayLayerAction::MarkMissed;
    }
    if in_live_resize {
        return DisplayLayerAction::DrawSyncInLiveResize;
    }
    if appkit_in_live_resize || !display_link_running {
        return DisplayLayerAction::DrawSyncOneShot;
    }
    DisplayLayerAction::DeferToDisplayLink
}

fn enqueue_pending_resize(pending_resize: &mut Option<Size<Pixels>>, size: Size<Pixels>) -> bool {
    let should_schedule = pending_resize.is_none();
    *pending_resize = Some(size);
    should_schedule
}

fn take_pending_resize(
    pending_resize: &mut Option<Size<Pixels>>,
    closed: bool,
) -> Option<Size<Pixels>> {
    let size = pending_resize.take();
    if closed { None } else { size }
}

#[cfg(test)]
mod idle_wake_tests {
    use super::*;

    #[test]
    fn display_link_start_policy_handles_initial_show_occlusion_and_close() {
        // Только что открытое видимое окно запускает DisplayLink до первого `windowDidChangeOcclusionState:`.
        assert!(should_start_display_link(
            false, false, false, true, true, false
        ));
        // Скрытое (`show == false`) или свёрнутое окно не запускает DisplayLink.
        assert!(!should_start_display_link(
            false, false, false, false, false, false
        ));
        assert!(!should_start_display_link(
            false, false, false, true, false, false
        ));
        assert!(!should_start_display_link(
            false, false, false, true, true, true
        ));
        // После первого `windowDidChangeOcclusionState:` решение полностью следует `occlusionState`.
        assert!(!should_start_display_link(
            false, false, false, false, true, false
        ));
        assert!(should_start_display_link(
            false, false, true, false, true, false
        ));
        // Во время интерактивного live resize DisplayLink не перезапускается даже при видимом окне.
        assert!(!should_start_display_link(
            false, true, true, false, true, false
        ));
        assert!(!should_start_display_link(
            false, true, false, true, true, false
        ));
        // Закрытое окно никогда не перезапускает DisplayLink (сохраняет фикс d2cacecbaa).
        assert!(!should_start_display_link(
            true, false, true, false, true, false
        ));
        assert!(!should_start_display_link(
            true, false, false, true, true, false
        ));
    }

    #[test]
    fn display_layer_action_separates_programmatic_resize_live_resize_and_initial_frame() {
        // Закрытое окно всегда игнорирует `displayLayer:`.
        assert_eq!(
            display_layer_action(true, false, false, false, false),
            DisplayLayerAction::Ignore
        );
        assert_eq!(
            display_layer_action(true, true, true, true, true),
            DisplayLayerAction::Ignore
        );

        // До регистрации `on_request_frame` отмечаем пропущенный `displayLayer:`.
        assert_eq!(
            display_layer_action(false, false, false, false, false),
            DisplayLayerAction::MarkMissed
        );
        assert_eq!(
            display_layer_action(false, false, true, true, false),
            DisplayLayerAction::MarkMissed
        );

        // Интерактивный live resize (`windowWillStartLiveResize:`): синхронный кадр без перезапуска DisplayLink.
        assert_eq!(
            display_layer_action(false, true, true, false, false),
            DisplayLayerAction::DrawSyncInLiveResize
        );
        assert_eq!(
            display_layer_action(false, true, true, true, false),
            DisplayLayerAction::DrawSyncInLiveResize
        );

        // Первый кадр до запуска DisplayLink или `inLiveResize` без уведомления: одноразовый синхронный кадр.
        assert_eq!(
            display_layer_action(false, true, false, false, false),
            DisplayLayerAction::DrawSyncOneShot
        );
        assert_eq!(
            display_layer_action(false, true, false, true, true),
            DisplayLayerAction::DrawSyncOneShot
        );

        // Программный `setContentSize:` при работающем DisplayLink: не срываем такт 120 Гц.
        assert_eq!(
            display_layer_action(false, true, false, false, true),
            DisplayLayerAction::DeferToDisplayLink
        );
    }

    #[test]
    fn pending_resize_coalesces_bursts_and_drops_on_close() {
        let mut pending = None;
        let first = size(px(800.), px(600.));
        let second = size(px(900.), px(600.));
        let third = size(px(1024.), px(768.));

        assert!(enqueue_pending_resize(&mut pending, first));
        assert!(!enqueue_pending_resize(&mut pending, second));
        assert_eq!(take_pending_resize(&mut pending, false), Some(second));
        assert_eq!(take_pending_resize(&mut pending, false), None);

        // После снятия задачи новый `resize` снова планирует применение.
        assert!(enqueue_pending_resize(&mut pending, third));
        // После закрытия окна отложенный `setContentSize:` не выполняется.
        assert_eq!(take_pending_resize(&mut pending, true), None);
        assert!(pending.is_none());
    }

    // Без окна: проверяет селекторы и передачу CAFrameRateRange, на которых опыт упал бы ночью.
    #[test]
    fn idle_wake_link_requests_120_hz_and_pauses_after_hold() {
        autoreleasepool(|_| unsafe {
            let view: Id = msg_send![class!(NSView), alloc];
            let view: Id = msg_send![
                view,
                initWithFrame: NSRect::new(NSPoint::new(0., 0.), NSSize::new(100., 100.))
            ];
            if !is_macos_version_at_least(NSOperatingSystemVersion {
                majorVersion: 14,
                minorVersion: 0,
                patchVersion: 0,
            }) {
                let _: () = msg_send![view, release];
                return;
            }
            let mut link = IdleWakeLink::new(view).expect("NSView.displayLink");
            let range: CAFrameRateRange = msg_send![link.link, preferredFrameRateRange];
            assert_eq!(
                (range.minimum, range.maximum, range.preferred),
                (120., 120., 120.)
            );
            let paused: bool = msg_send![link.link, isPaused];
            assert!(paused);

            let now = std::time::Instant::now();
            link.arm(now, Duration::from_millis(500));
            let paused: bool = msg_send![link.link, isPaused];
            assert!(!paused);
            link.expire(now + Duration::from_millis(499));
            assert!(!link.paused);
            link.expire(now + Duration::from_millis(500));
            let paused: bool = msg_send![link.link, isPaused];
            assert!(paused);

            drop(link);
            let _: () = msg_send![view, release];
        });
    }
}
