use super::{
    BoolExt, Id, MacKeyboardLayout, MacKeyboardMapper, NIL,
    attributed_string::{NSAttributedString, NSMutableAttributedString},
    events::key_to_native,
    get_ivar, ns_string, renderer, set_ivar,
};
use crate::{
    Action, AnyWindowHandle, BackgroundExecutor, ClipboardEntry, ClipboardItem, ClipboardString,
    CursorStyle, ExternalPaths, ForegroundExecutor, HapticFeedbackStyle, Image, ImageFormat,
    KeyContext, Keymap, MacActivationPolicy, MacDispatcher, MacDisplay, MacWindow, Menu, MenuItem,
    OsMenu, OwnedMenu, PathPromptOptions, Platform, PlatformDisplay, PlatformKeyboardLayout,
    PlatformKeyboardMapper, PlatformTextSystem, PlatformWindow, Result, SystemMenuType, Task,
    WindowAppearance, WindowParams, hash,
};
use anyhow::{Context as _, anyhow};
use block2::RcBlock;
use core_foundation::{
    base::{CFRelease, CFType, CFTypeRef, OSStatus, TCFType},
    boolean::CFBoolean,
    data::CFData,
    dictionary::{CFDictionary, CFDictionaryRef, CFMutableDictionary},
    runloop::CFRunLoopRun,
    string::{CFString, CFStringRef},
};
use ctor::ctor;
use futures::channel::oneshot;
use itertools::Itertools;
use objc2::{
    class, msg_send,
    rc::{Retained, autoreleasepool},
    runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Sel},
    sel,
};
#[allow(deprecated)]
use objc2_app_kit::NSFilenamesPboardType;
use objc2_app_kit::{
    NSAppearance, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSAppearanceNameVibrantDark,
    NSAppearanceNameVibrantLight, NSApplicationActivationPolicy, NSControlStateValueOn,
    NSEventModifierFlags, NSHapticFeedbackManager, NSHapticFeedbackPattern,
    NSHapticFeedbackPerformanceTime, NSHapticFeedbackPerformer, NSModalResponse, NSModalResponseOK,
    NSPasteboard, NSPasteboardNameFind, NSPasteboardTypePNG, NSPasteboardTypeRTF,
    NSPasteboardTypeRTFD, NSPasteboardTypeString, NSPasteboardTypeTIFF,
    NSWorkspaceDidWakeNotification,
};
use objc2_foundation::{
    NSCopying, NSData, NSInteger, NSProcessInfo, NSRange, NSString, NSUInteger,
};
use parking_lot::Mutex;
use ptr::null_mut;
use semver::Version;
use std::{
    cell::Cell,
    convert::TryInto,
    ffi::{CStr, OsStr, c_void},
    os::{raw::c_char, unix::ffi::OsStrExt},
    path::{Path, PathBuf},
    ptr,
    rc::Rc,
    slice, str,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};
use strum::IntoEnumIterator;
use util::{ResultExt, new_std_command};

#[allow(non_upper_case_globals)]
const NSUTF8StringEncoding: NSUInteger = 4;

const MAC_PLATFORM_IVAR: &CStr = c"platform";
static mut APP_CLASS: *const AnyClass = ptr::null();
static mut APP_DELEGATE_CLASS: *const AnyClass = ptr::null();

#[ctor]
unsafe fn build_classes() {
    unsafe {
        APP_CLASS = {
            let mut decl = ClassBuilder::new(c"GPUIApplication", class!(NSApplication)).unwrap();
            decl.add_ivar::<*mut c_void>(MAC_PLATFORM_IVAR);
            #[cfg(feature = "frame-trace")]
            decl.add_method(
                sel!(sendEvent:),
                trace_send_event as extern "C" fn(&'static mut AnyObject, Sel, Id),
            );
            decl.register()
        }
    };
    unsafe {
        APP_DELEGATE_CLASS = {
            let mut decl =
                ClassBuilder::new(c"GPUIApplicationDelegate", class!(NSResponder)).unwrap();
            decl.add_ivar::<*mut c_void>(MAC_PLATFORM_IVAR);
            decl.add_method(
                sel!(applicationWillFinishLaunching:),
                will_finish_launching as extern "C" fn(&'static mut AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(applicationDidFinishLaunching:),
                did_finish_launching as extern "C" fn(&'static mut AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(applicationShouldHandleReopen:hasVisibleWindows:),
                should_handle_reopen as extern "C" fn(&'static mut AnyObject, Sel, Id, Bool),
            );
            decl.add_method(
                sel!(applicationWillTerminate:),
                will_terminate as extern "C" fn(&'static mut AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(handleGPUIMenuItem:),
                handle_menu_item as extern "C" fn(&'static mut AnyObject, Sel, Id),
            );
            // Add menu item handlers so that OS save panels have the correct key commands
            decl.add_method(
                sel!(cut:),
                handle_menu_item as extern "C" fn(&'static mut AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(copy:),
                handle_menu_item as extern "C" fn(&'static mut AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(paste:),
                handle_menu_item as extern "C" fn(&'static mut AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(selectAll:),
                handle_menu_item as extern "C" fn(&'static mut AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(undo:),
                handle_menu_item as extern "C" fn(&'static mut AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(redo:),
                handle_menu_item as extern "C" fn(&'static mut AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(validateMenuItem:),
                validate_menu_item as extern "C" fn(&'static mut AnyObject, Sel, Id) -> Bool,
            );
            decl.add_method(
                sel!(menuWillOpen:),
                menu_will_open as extern "C" fn(&'static mut AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(applicationDockMenu:),
                handle_dock_menu as extern "C" fn(&'static mut AnyObject, Sel, Id) -> Id,
            );
            decl.add_method(
                sel!(application:openURLs:),
                open_urls as extern "C" fn(&'static mut AnyObject, Sel, Id, Id),
            );

            decl.add_method(
                sel!(onKeyboardLayoutChange:),
                on_keyboard_layout_change as extern "C" fn(&'static mut AnyObject, Sel, Id),
            );
            decl.add_method(
                sel!(onSystemWake:),
                on_system_wake as extern "C" fn(&'static mut AnyObject, Sel, Id),
            );

            decl.register()
        }
    }
}

#[cfg(feature = "frame-trace")]
extern "C" fn trace_send_event(this: &mut AnyObject, _: Sel, native_event: Id) {
    use crate::frame_trace::{
        FrameTraceInput, FrameTraceInputKind as Kind, FrameTraceInputPhase as Phase,
    };

    let received_time_ns = crate::frame_trace::monotonic_time_ns();
    let event_type: NSUInteger = unsafe { msg_send![native_event, type] };
    let event_type = event_type as u64;
    let input_kind = match event_type {
        1 | 3 | 25 => Some(Kind::PointerDown),
        2 | 4 | 26 => Some(Kind::PointerUp),
        5..=9 | 27 => Some(Kind::PointerMove),
        10 => Some(Kind::KeyDown),
        11 => Some(Kind::KeyUp),
        12 => Some(Kind::ModifiersChanged),
        18 => Some(Kind::Rotate),
        22 => Some(Kind::Scroll),
        30 => Some(Kind::Magnify),
        _ => None,
    };

    let input_sequence_id = input_kind.map_or(0, |kind| {
        let physical_time_seconds: f64 = unsafe { msg_send![native_event, timestamp] };
        let gesture_event = matches!(event_type, 18 | 22 | 30);
        let raw_phase: u64 = if gesture_event {
            let phase: NSUInteger = unsafe { msg_send![native_event, phase] };
            phase as u64
        } else {
            0
        };
        let phase = if raw_phase & ((1 << 0) | (1 << 5)) != 0 {
            Phase::Started
        } else if raw_phase & ((1 << 3) | (1 << 4)) != 0 {
            Phase::Ended
        } else if gesture_event {
            Phase::Moved
        } else {
            match kind {
                Kind::PointerDown | Kind::KeyDown => Phase::Started,
                Kind::PointerUp | Kind::KeyUp => Phase::Ended,
                Kind::PointerMove | Kind::ModifiersChanged => Phase::Moved,
                _ => Phase::None,
            }
        };
        let momentum_phase = if event_type == 22 {
            let phase: NSUInteger = unsafe { msg_send![native_event, momentumPhase] };
            phase as u64
        } else {
            0
        };
        let native_event_number = if matches!(event_type, 1..=9 | 25..=27) {
            let event_number: NSInteger = unsafe { msg_send![native_event, eventNumber] };
            u64::try_from(event_number).unwrap_or_default()
        } else {
            0
        };
        crate::frame_trace::record_input(FrameTraceInput {
            received_time_ns,
            physical_time_ns: crate::frame_trace::host_seconds_to_ns(physical_time_seconds),
            kind,
            phase,
            native_event_type: event_type,
            momentum_phase,
            native_event_number,
            parent_input_sequence_id: 0,
            flags: crate::frame_trace::FLAG_PHYSICAL_INPUT,
        })
    });

    let _input_scope =
        crate::frame_trace::enter_current_appkit_input_sequence_id(input_sequence_id);
    unsafe {
        let _: () = msg_send![super(this, class!(NSApplication)), sendEvent: native_event];
    }
}

struct MenuActionEntry {
    action: Box<dyn Action>,
    disabled: bool,
}

struct MacHaptics {
    supported: bool,
}

impl MacHaptics {
    fn new(headless: bool) -> Self {
        Self {
            supported: !headless,
        }
    }

    fn supported(&self) -> bool {
        self.supported
    }

    fn play(&self, style: HapticFeedbackStyle) {
        if !self.supported {
            return;
        }
        let pattern = match style {
            HapticFeedbackStyle::Generic => NSHapticFeedbackPattern::Generic,
            HapticFeedbackStyle::Alignment => NSHapticFeedbackPattern::Alignment,
            HapticFeedbackStyle::LevelChange => NSHapticFeedbackPattern::LevelChange,
        };
        let performer = NSHapticFeedbackManager::defaultPerformer();
        performer
            .performFeedbackPattern_performanceTime(pattern, NSHapticFeedbackPerformanceTime::Now);
    }
}

fn to_ns_activation_policy(policy: MacActivationPolicy) -> NSApplicationActivationPolicy {
    match policy {
        MacActivationPolicy::Regular => NSApplicationActivationPolicy::Regular,
        MacActivationPolicy::Accessory => NSApplicationActivationPolicy::Accessory,
        MacActivationPolicy::Prohibited => NSApplicationActivationPolicy::Prohibited,
    }
}

pub(crate) struct MacPlatform(Mutex<MacPlatformState>);

pub(crate) struct MacPlatformState {
    background_executor: BackgroundExecutor,
    foreground_executor: ForegroundExecutor,
    text_system: Arc<dyn PlatformTextSystem>,
    renderer_context: renderer::Context,
    headless: bool,
    activation_policy: Option<MacActivationPolicy>,
    pasteboard: Option<Retained<NSPasteboard>>,
    find_pasteboard: Option<Retained<NSPasteboard>>,
    text_hash_pasteboard_type: Retained<NSString>,
    metadata_pasteboard_type: Retained<NSString>,
    haptics: MacHaptics,
    cursor_visible: Arc<AtomicBool>,
    reopen: Option<Box<dyn FnMut()>>,
    on_keyboard_layout_change: Option<Box<dyn FnMut()>>,
    on_system_wake: Option<Box<dyn FnMut()>>,
    system_wake_observer_registered: bool,
    quit: Option<Box<dyn FnMut()>>,
    menu_command: Option<Box<dyn FnMut(&dyn Action)>>,
    validate_menu_command: Option<Box<dyn FnMut(&dyn Action) -> bool>>,
    will_open_menu: Option<Box<dyn FnMut()>>,
    menu_actions: Vec<MenuActionEntry>,
    open_urls: Option<Box<dyn FnMut(Vec<String>)>>,
    finish_launching: Option<Box<dyn FnOnce()>>,
    dock_menu: Option<Id>,
    menus: Option<Vec<OwnedMenu>>,
    keyboard_mapper: Rc<MacKeyboardMapper>,
}

impl Default for MacPlatform {
    fn default() -> Self {
        Self::new(false)
    }
}

impl MacPlatform {
    pub(crate) fn new(headless: bool) -> Self {
        Self::build_platform(headless)
    }

    #[cfg(feature = "testing-hooks")]
    pub(crate) fn new_with_activation_policy(
        headless: bool,
        activation_policy: MacActivationPolicy,
    ) -> Self {
        let platform = Self::build_platform(headless);
        platform.0.lock().activation_policy = Some(activation_policy);
        platform
    }

    fn build_platform(headless: bool) -> Self {
        let dispatcher = Arc::new(MacDispatcher);

        #[cfg(feature = "font-kit")]
        let text_system = Arc::new(crate::MacTextSystem::new());

        #[cfg(not(feature = "font-kit"))]
        let text_system = {
            if !headless {
                log::warn!(
                    "gpui was compiled without the `font-kit` feature; falling back to NoopTextSystem, text will not render"
                );
            }
            Arc::new(crate::NoopTextSystem::new())
        };

        let keyboard_layout = MacKeyboardLayout::new();
        let keyboard_mapper = Rc::new(MacKeyboardMapper::new(keyboard_layout.id()));

        Self(Mutex::new(MacPlatformState {
            headless,
            activation_policy: None,
            text_system,
            background_executor: BackgroundExecutor::new(dispatcher.clone()),
            foreground_executor: ForegroundExecutor::new(dispatcher),
            renderer_context: renderer::Context::default(),
            pasteboard: None,
            find_pasteboard: None,
            text_hash_pasteboard_type: ns_string("zed-text-hash"),
            metadata_pasteboard_type: ns_string("zed-metadata"),
            haptics: MacHaptics::new(headless),
            cursor_visible: Arc::new(AtomicBool::new(true)),
            reopen: None,
            quit: None,
            menu_command: None,
            validate_menu_command: None,
            will_open_menu: None,
            menu_actions: Default::default(),
            open_urls: None,
            finish_launching: None,
            dock_menu: None,
            on_keyboard_layout_change: None,
            on_system_wake: None,
            system_wake_observer_registered: false,
            menus: None,
            keyboard_mapper,
        }))
    }

    fn read_from_pasteboard(&self, pasteboard: &NSPasteboard, kind: &NSString) -> Option<Vec<u8>> {
        pasteboard.dataForType(kind).map(|data| data.to_vec())
    }

    unsafe fn create_menu_bar(
        &self,
        menus: &Vec<Menu>,
        delegate: Id,
        actions: &mut Vec<MenuActionEntry>,
        keymap: &Keymap,
    ) -> Id {
        unsafe {
            let application_menu: Id = msg_send![class!(NSMenu), new];
            let application_menu: Id = msg_send![application_menu, autorelease];
            let _: () = msg_send![application_menu, setDelegate: delegate];

            for menu_config in menus {
                let menu: Id = msg_send![class!(NSMenu), new];
                let menu: Id = msg_send![menu, autorelease];
                let menu_title = ns_string(&menu_config.name);
                let _: () = msg_send![menu, setTitle: &*menu_title];
                let _: () = msg_send![menu, setDelegate: delegate];

                for item_config in &menu_config.items {
                    let menu_item = Self::create_menu_item(item_config, delegate, actions, keymap);
                    let _: () = msg_send![menu, addItem: menu_item];
                }

                let menu_item: Id = msg_send![class!(NSMenuItem), new];
                let menu_item: Id = msg_send![menu_item, autorelease];
                let _: () = msg_send![menu_item, setTitle: &*menu_title];
                let _: () = msg_send![menu_item, setSubmenu: menu];
                let _: () = msg_send![application_menu, addItem: menu_item];

                if menu_config.name == "Window" {
                    let app: Id = msg_send![APP_CLASS, sharedApplication];
                    let _: () = msg_send![app, setWindowsMenu: menu];
                }
            }

            application_menu
        }
    }

    unsafe fn create_dock_menu(
        &self,
        menu_items: Vec<MenuItem>,
        delegate: Id,
        actions: &mut Vec<MenuActionEntry>,
        keymap: &Keymap,
    ) -> Id {
        unsafe {
            let dock_menu: Id = msg_send![class!(NSMenu), new];
            let _: () = msg_send![dock_menu, setDelegate: delegate];
            for item_config in menu_items {
                let menu_item = Self::create_menu_item(&item_config, delegate, actions, keymap);
                let _: () = msg_send![dock_menu, addItem: menu_item];
            }

            dock_menu
        }
    }

    unsafe fn create_menu_item(
        item: &MenuItem,
        delegate: Id,
        actions: &mut Vec<MenuActionEntry>,
        keymap: &Keymap,
    ) -> Id {
        static DEFAULT_CONTEXT: OnceLock<Vec<KeyContext>> = OnceLock::new();

        unsafe {
            match item {
                MenuItem::Separator => msg_send![class!(NSMenuItem), separatorItem],
                MenuItem::Action {
                    name,
                    action,
                    os_action,
                    checked,
                    disabled,
                } => {
                    // Note that this is intentionally using earlier bindings, whereas typically
                    // later ones take display precedence. See the discussion on
                    // https://github.com/zed-industries/zed/issues/23621
                    let keystrokes = keymap
                        .bindings_for_action(action.as_ref())
                        .find_or_first(|binding| {
                            binding.predicate().is_none_or(|predicate| {
                                predicate.eval(DEFAULT_CONTEXT.get_or_init(|| {
                                    let mut workspace_context = KeyContext::new_with_defaults();
                                    workspace_context.add("Workspace");
                                    let mut pane_context = KeyContext::new_with_defaults();
                                    pane_context.add("Pane");
                                    let mut editor_context = KeyContext::new_with_defaults();
                                    editor_context.add("Editor");

                                    pane_context.extend(&editor_context);
                                    workspace_context.extend(&pane_context);
                                    vec![workspace_context]
                                }))
                            })
                        })
                        .map(|binding| binding.keystrokes());

                    let selector = match os_action {
                        Some(crate::OsAction::Cut) => sel!(cut:),
                        Some(crate::OsAction::Copy) => sel!(copy:),
                        Some(crate::OsAction::Paste) => sel!(paste:),
                        Some(crate::OsAction::SelectAll) => sel!(selectAll:),
                        // "undo:" and "redo:" are always disabled in our case, as
                        // we don't have a NSTextView/NSTextField to enable them on.
                        Some(crate::OsAction::Undo) => sel!(handleGPUIMenuItem:),
                        Some(crate::OsAction::Redo) => sel!(handleGPUIMenuItem:),
                        None => sel!(handleGPUIMenuItem:),
                    };

                    let item: Id;
                    let title = ns_string(name);
                    if let Some(keystrokes) = keystrokes {
                        if keystrokes.len() == 1 {
                            let keystroke = &keystrokes[0];
                            let mut mask = NSEventModifierFlags::empty();
                            for (modifier, flag) in &[
                                (
                                    keystroke.modifiers().platform,
                                    NSEventModifierFlags::Command,
                                ),
                                (keystroke.modifiers().control, NSEventModifierFlags::Control),
                                (keystroke.modifiers().alt, NSEventModifierFlags::Option),
                                (keystroke.modifiers().shift, NSEventModifierFlags::Shift),
                            ] {
                                if *modifier {
                                    mask |= *flag;
                                }
                            }

                            let key_equiv = ns_string(key_to_native(keystroke.key()).as_ref());
                            let allocated: Id = msg_send![class!(NSMenuItem), alloc];
                            let initialized: Id = msg_send![
                                allocated,
                                initWithTitle: &*title,
                                action: selector,
                                keyEquivalent: &*key_equiv
                            ];
                            item = msg_send![initialized, autorelease];
                            if Self::os_version() >= Version::new(12, 0, 0) {
                                let _: () = msg_send![
                                    item,
                                    setAllowsAutomaticKeyEquivalentLocalization: Bool::NO
                                ];
                            }
                            let _: () = msg_send![item, setKeyEquivalentModifierMask: mask];
                        } else {
                            let empty = ns_string("");
                            let allocated: Id = msg_send![class!(NSMenuItem), alloc];
                            let initialized: Id = msg_send![
                                allocated,
                                initWithTitle: &*title,
                                action: selector,
                                keyEquivalent: &*empty
                            ];
                            item = msg_send![initialized, autorelease];
                        }
                    } else {
                        let empty = ns_string("");
                        let allocated: Id = msg_send![class!(NSMenuItem), alloc];
                        let initialized: Id = msg_send![
                            allocated,
                            initWithTitle: &*title,
                            action: selector,
                            keyEquivalent: &*empty
                        ];
                        item = msg_send![initialized, autorelease];
                    }

                    if *checked {
                        let _: () = msg_send![item, setState: NSControlStateValueOn];
                    }
                    let _: () = msg_send![item, setEnabled: (!*disabled).to_objc()];

                    let tag = actions.len() as NSInteger;
                    let _: () = msg_send![item, setTag: tag];
                    actions.push(MenuActionEntry {
                        action: action.boxed_clone(),
                        disabled: *disabled,
                    });
                    item
                }
                MenuItem::Submenu(Menu { name, items }) => {
                    let item: Id = msg_send![class!(NSMenuItem), new];
                    let item: Id = msg_send![item, autorelease];
                    let submenu: Id = msg_send![class!(NSMenu), new];
                    let submenu: Id = msg_send![submenu, autorelease];
                    let _: () = msg_send![submenu, setDelegate: delegate];
                    for subitem in items {
                        let menu_item = Self::create_menu_item(subitem, delegate, actions, keymap);
                        let _: () = msg_send![submenu, addItem: menu_item];
                    }
                    let _: () = msg_send![item, setSubmenu: submenu];
                    let title = ns_string(name);
                    let _: () = msg_send![item, setTitle: &*title];
                    item
                }
                MenuItem::SystemMenu(OsMenu { name, menu_type }) => {
                    let item: Id = msg_send![class!(NSMenuItem), new];
                    let item: Id = msg_send![item, autorelease];
                    let submenu: Id = msg_send![class!(NSMenu), new];
                    let submenu: Id = msg_send![submenu, autorelease];
                    let _: () = msg_send![submenu, setDelegate: delegate];
                    let _: () = msg_send![item, setSubmenu: submenu];
                    let title = ns_string(name);
                    let _: () = msg_send![item, setTitle: &*title];

                    match menu_type {
                        SystemMenuType::Services => {
                            let app: Id = msg_send![APP_CLASS, sharedApplication];
                            let _: () = msg_send![app, setServicesMenu: item];
                        }
                    }

                    item
                }
            }
        }
    }

    fn os_version() -> Version {
        let version = NSProcessInfo::processInfo().operatingSystemVersion();
        Version::new(
            version.majorVersion as u64,
            version.minorVersion as u64,
            version.patchVersion as u64,
        )
    }
}

impl Platform for MacPlatform {
    fn background_executor(&self) -> BackgroundExecutor {
        self.0.lock().background_executor.clone()
    }

    fn foreground_executor(&self) -> crate::ForegroundExecutor {
        self.0.lock().foreground_executor.clone()
    }

    fn text_system(&self) -> Arc<dyn PlatformTextSystem> {
        self.0.lock().text_system.clone()
    }

    fn run(&self, on_finish_launching: Box<dyn FnOnce()>) {
        let mut state = self.0.lock();
        if state.headless {
            drop(state);
            on_finish_launching();
            unsafe { CFRunLoopRun() };
        } else {
            state.finish_launching = Some(on_finish_launching);
            drop(state);
        }

        unsafe {
            let app: Id = msg_send![APP_CLASS, sharedApplication];
            let app_delegate: Id = msg_send![APP_DELEGATE_CLASS, new];
            let _: () = msg_send![app, setDelegate: app_delegate];

            let self_ptr = self as *const Self as *const c_void;
            set_ivar(&*app, MAC_PLATFORM_IVAR, self_ptr);
            set_ivar(&*app_delegate, MAC_PLATFORM_IVAR, self_ptr);

            autoreleasepool(|_| {
                let _: () = msg_send![app, run];
            });

            set_ivar(&*app, MAC_PLATFORM_IVAR, null_mut::<c_void>());
            let delegate: Id = msg_send![app, delegate];
            if !delegate.is_null() {
                set_ivar(&*delegate, MAC_PLATFORM_IVAR, null_mut::<c_void>());
            }
        }
    }

    fn quit(&self) {
        // Quitting the app causes us to close windows, which invokes `Window::on_close` callbacks
        // synchronously before this method terminates. If we call `Platform::quit` while holding a
        // borrow of the app state (which most of the time we will do), we will end up
        // double-borrowing the app state in the `on_close` callbacks for our open windows. To solve
        // this, we make quitting the application asynchronous so that we aren't holding borrows to
        // the app state on the stack when we actually terminate the app.

        unsafe {
            dispatch2::DispatchQueue::main().exec_async_f(ptr::null_mut(), quit);
        }

        extern "C" fn quit(_: *mut c_void) {
            unsafe {
                let app: Id = msg_send![class!(NSApplication), sharedApplication];
                let _: () = msg_send![app, terminate: NIL];
            }
        }
    }

    fn restart(&self, binary_path: Option<PathBuf>) {
        use std::os::unix::process::CommandExt as _;

        let app_pid = std::process::id().to_string();
        let Some(app_path) = binary_path
            .or_else(|| {
                self.app_path()
                    .ok()
                    // When the app is not bundled, `app_path` returns the
                    // directory containing the executable. Disregard this
                    // and get the path to the executable itself.
                    .and_then(|path| (path.extension()?.to_str()? == "app").then_some(path))
            })
            .or_else(|| std::env::current_exe().log_err())
        else {
            return;
        };

        // Wait until this process has exited and then re-open this path.
        let script = r#"
            while kill -0 $0 2> /dev/null; do
                sleep 0.1
            done
            open "$1"
        "#;

        #[allow(
            clippy::disallowed_methods,
            reason = "We are restarting ourselves, using std command thus is fine"
        )]
        let restart_process = new_std_command("/bin/bash")
            .arg("-c")
            .arg(script)
            .arg(app_pid)
            .arg(app_path)
            .process_group(0)
            .spawn();

        match restart_process {
            Ok(_) => self.quit(),
            Err(e) => log::error!("failed to spawn restart script: {:?}", e),
        }
    }

    fn activate(&self, ignoring_other_apps: bool) {
        unsafe {
            let app: Id = msg_send![class!(NSApplication), sharedApplication];
            let _: () = msg_send![app, activateIgnoringOtherApps: ignoring_other_apps.to_objc()];
        }
    }

    fn hide(&self) {
        unsafe {
            let app: Id = msg_send![class!(NSApplication), sharedApplication];
            let _: () = msg_send![app, hide: NIL];
        }
    }

    fn hide_other_apps(&self) {
        unsafe {
            let app: Id = msg_send![class!(NSApplication), sharedApplication];
            let _: () = msg_send![app, hideOtherApplications: NIL];
        }
    }

    fn unhide_other_apps(&self) {
        unsafe {
            let app: Id = msg_send![class!(NSApplication), sharedApplication];
            let _: () = msg_send![app, unhideAllApplications: NIL];
        }
    }

    fn primary_display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        Some(Rc::new(MacDisplay::primary()))
    }

    fn displays(&self) -> Vec<Rc<dyn PlatformDisplay>> {
        MacDisplay::all()
            .map(|screen| Rc::new(screen) as Rc<_>)
            .collect()
    }

    #[cfg(feature = "screen-capture")]
    fn is_screen_capture_supported(&self) -> bool {
        let min_version = objc2_foundation::NSOperatingSystemVersion {
            majorVersion: 12,
            minorVersion: 3,
            patchVersion: 0,
        };
        super::is_macos_version_at_least(min_version)
    }

    #[cfg(feature = "screen-capture")]
    fn screen_capture_sources(
        &self,
    ) -> oneshot::Receiver<Result<Vec<Rc<dyn crate::ScreenCaptureSource>>>> {
        super::screen_capture::get_sources()
    }

    fn active_window(&self) -> Option<AnyWindowHandle> {
        MacWindow::active_window()
    }

    // Returns the windows ordered front-to-back, meaning that the active
    // window is the first one in the returned vec.
    fn window_stack(&self) -> Option<Vec<AnyWindowHandle>> {
        Some(MacWindow::ordered_windows())
    }

    fn open_window(
        &self,
        handle: AnyWindowHandle,
        options: WindowParams,
    ) -> Result<Box<dyn PlatformWindow>> {
        let (renderer_context, cursor_visible) = {
            let state = self.0.lock();
            (state.renderer_context.clone(), state.cursor_visible.clone())
        };
        Ok(Box::new(MacWindow::open(
            handle,
            options,
            self.foreground_executor(),
            renderer_context,
            cursor_visible,
        )))
    }

    fn should_draw_window_on_open(&self, show: bool) -> bool {
        should_draw_mac_window_on_open(self.0.lock().headless, show)
    }

    fn window_appearance(&self) -> WindowAppearance {
        unsafe {
            let app: Id = msg_send![class!(NSApplication), sharedApplication];
            let appearance: Id = msg_send![app, effectiveAppearance];
            WindowAppearance::from_native(appearance)
        }
    }

    fn open_url(&self, url: &str) {
        unsafe {
            let url_str = ns_string(url);
            let allocated: Id = msg_send![class!(NSURL), alloc];
            let ns_url: Id = msg_send![allocated, initWithString: &*url_str];
            if ns_url.is_null() {
                log::error!("Failed to create NSURL from string: {}", url);
                return;
            }
            let url: Id = msg_send![ns_url, autorelease];
            let workspace: Id = msg_send![class!(NSWorkspace), sharedWorkspace];
            let _: bool = msg_send![workspace, openURL: url];
        }
    }

    fn register_url_scheme(&self, scheme: &str) -> Task<anyhow::Result<()>> {
        // API only available post Monterey
        // https://developer.apple.com/documentation/appkit/nsworkspace/3753004-setdefaultapplicationaturl
        let (done_tx, done_rx) = oneshot::channel();
        if Self::os_version() < Version::new(12, 0, 0) {
            return Task::ready(Err(anyhow!(
                "macOS 12.0 or later is required to register URL schemes"
            )));
        }

        let bundle_id = unsafe {
            let bundle: Id = msg_send![class!(NSBundle), mainBundle];
            let bundle_id: Id = msg_send![bundle, bundleIdentifier];
            if bundle_id == NIL {
                return Task::ready(Err(anyhow!("Can only register URL scheme in bundled apps")));
            }
            bundle_id
        };

        unsafe {
            let workspace: Id = msg_send![class!(NSWorkspace), sharedWorkspace];
            let scheme = ns_string(scheme);
            let app: Id = msg_send![workspace, URLForApplicationWithBundleIdentifier: bundle_id];
            if app == NIL {
                return Task::ready(Err(anyhow!(
                    "Cannot register URL scheme until app is installed"
                )));
            }
            let done_tx = Cell::new(Some(done_tx));
            let block = RcBlock::new(move |error: Id| {
                let result = if error == NIL {
                    Ok(())
                } else {
                    let msg: Id = msg_send![error, localizedDescription];
                    Err(anyhow!("Failed to register: {msg:?}"))
                };

                if let Some(done_tx) = done_tx.take() {
                    let _ = done_tx.send(result);
                }
            });
            let _: () = msg_send![
                workspace,
                setDefaultApplicationAtURL: app,
                toOpenURLsWithScheme: &*scheme,
                completionHandler: &*block
            ];
        }

        self.background_executor()
            .spawn(async { crate::Flatten::flatten(done_rx.await.map_err(|e| anyhow!(e))) })
    }

    fn request_notification_permission(&self) -> Task<Result<crate::NotificationPermission>> {
        if let Err(err) = ensure_macos_app_bundle() {
            return Task::ready(Err(err));
        }

        let Some(center_class) = objc2::runtime::AnyClass::get(c"UNUserNotificationCenter") else {
            return Task::ready(Err(anyhow!(
                "UNUserNotificationCenter class is unavailable"
            )));
        };

        let (done_tx, done_rx) = oneshot::channel();
        let done_tx = Cell::new(Some(done_tx));
        unsafe {
            let center: Id = msg_send![center_class, currentNotificationCenter];
            if center == NIL {
                return Task::ready(Err(anyhow!(
                    "UNUserNotificationCenter returned nil notification center"
                )));
            }
            // UNAuthorizationOptionBadge (1) | Sound (2) | Alert (4) = 7
            let options: usize = 1 | 2 | 4;
            let block = RcBlock::new(move |granted: Bool, error: Id| {
                let result = if error != NIL {
                    let desc: Id = msg_send![error, localizedDescription];
                    Err(anyhow!("notification authorization failed: {desc:?}"))
                } else if granted.as_bool() {
                    Ok(crate::NotificationPermission::Authorized)
                } else {
                    Ok(crate::NotificationPermission::Denied)
                };
                if let Some(tx) = done_tx.take() {
                    let _ = tx.send(result);
                }
            });
            let _: () = msg_send![
                center,
                requestAuthorizationWithOptions: options,
                completionHandler: &*block
            ];
        }

        self.background_executor()
            .spawn(async { crate::Flatten::flatten(done_rx.await.map_err(|e| anyhow!(e))) })
    }

    fn send_system_notification(
        &self,
        notification: crate::SystemNotification,
    ) -> Task<Result<()>> {
        if let Err(err) = ensure_macos_app_bundle() {
            return Task::ready(Err(err));
        }

        let (Some(center_class), Some(content_class), Some(request_class)) = (
            objc2::runtime::AnyClass::get(c"UNUserNotificationCenter"),
            objc2::runtime::AnyClass::get(c"UNMutableNotificationContent"),
            objc2::runtime::AnyClass::get(c"UNNotificationRequest"),
        ) else {
            return Task::ready(Err(anyhow!(
                "UserNotifications framework classes are unavailable"
            )));
        };

        let (done_tx, done_rx) = oneshot::channel();
        let done_tx = Cell::new(Some(done_tx));
        unsafe {
            let center: Id = msg_send![center_class, currentNotificationCenter];
            if center == NIL {
                return Task::ready(Err(anyhow!(
                    "UNUserNotificationCenter returned nil notification center"
                )));
            }
            let content: Id = msg_send![content_class, new];
            let title = ns_string(&notification.title);
            let body = ns_string(&notification.body);
            let _: () = msg_send![content, setTitle: &*title];
            let _: () = msg_send![content, setBody: &*body];
            if let Some(subtitle) = &notification.subtitle {
                let subtitle = ns_string(subtitle);
                let _: () = msg_send![content, setSubtitle: &*subtitle];
            }
            if notification.sound
                && let Some(sound_class) = objc2::runtime::AnyClass::get(c"UNNotificationSound")
            {
                let sound: Id = msg_send![sound_class, defaultSound];
                let _: () = msg_send![content, setSound: sound];
            }

            let identifier = notification
                .id
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let identifier = ns_string(&identifier);
            let request: Id = msg_send![
                request_class,
                requestWithIdentifier: &*identifier,
                content: content,
                trigger: NIL
            ];
            let _: () = msg_send![content, release];

            let block = RcBlock::new(move |error: Id| {
                let result = if error == NIL {
                    Ok(())
                } else {
                    let desc: Id = msg_send![error, localizedDescription];
                    Err(anyhow!("failed to schedule notification: {desc:?}"))
                };
                if let Some(tx) = done_tx.take() {
                    let _ = tx.send(result);
                }
            });
            let _: () = msg_send![
                center,
                addNotificationRequest: request,
                withCompletionHandler: &*block
            ];
        }

        self.background_executor()
            .spawn(async { crate::Flatten::flatten(done_rx.await.map_err(|e| anyhow!(e))) })
    }

    fn on_open_urls(&self, callback: Box<dyn FnMut(Vec<String>)>) {
        self.0.lock().open_urls = Some(callback);
    }

    fn prompt_for_paths(
        &self,
        options: PathPromptOptions,
    ) -> oneshot::Receiver<Result<Option<Vec<PathBuf>>>> {
        let (done_tx, done_rx) = oneshot::channel();
        self.foreground_executor()
            .spawn(async move {
                let _hang_guard = crate::HangWatchdog::pause_guard();
                unsafe {
                    let panel: Id = msg_send![class!(NSOpenPanel), openPanel];
                    let _: () =
                        msg_send![panel, setCanChooseDirectories: options.directories.to_objc()];
                    let _: () = msg_send![panel, setCanChooseFiles: options.files.to_objc()];
                    let _: () =
                        msg_send![panel, setAllowsMultipleSelection: options.multiple.to_objc()];
                    let _: () = msg_send![panel, setCanCreateDirectories: Bool::YES];
                    let _: () = msg_send![panel, setResolvesAliases: Bool::NO];
                    let done_tx = Cell::new(Some(done_tx));
                    let block = RcBlock::new(move |response: NSModalResponse| {
                        let result = if response == NSModalResponseOK {
                            let mut result = Vec::new();
                            let urls: Id = msg_send![panel, URLs];
                            let count: NSUInteger = msg_send![urls, count];
                            for i in 0..count {
                                let url: Id = msg_send![urls, objectAtIndex: i];
                                let is_file_url: bool = msg_send![url, isFileURL];
                                if is_file_url && let Ok(path) = ns_url_to_path(url) {
                                    result.push(path)
                                }
                            }
                            Some(result)
                        } else {
                            None
                        };

                        if let Some(done_tx) = done_tx.take() {
                            let _ = done_tx.send(Ok(result));
                        }
                    });

                    if let Some(prompt) = options.prompt {
                        let prompt = ns_string(&prompt);
                        let _: () = msg_send![panel, setPrompt: &*prompt];
                    }

                    let _: () = msg_send![panel, beginWithCompletionHandler: &*block];
                }
            })
            .detach();
        done_rx
    }

    fn prompt_for_new_path(
        &self,
        directory: &Path,
        suggested_name: Option<&str>,
    ) -> oneshot::Receiver<Result<Option<PathBuf>>> {
        let directory = directory.to_owned();
        let suggested_name = suggested_name.map(|s| s.to_owned());
        let (done_tx, done_rx) = oneshot::channel();
        self.foreground_executor()
            .spawn(async move {
                unsafe {
                    let panel: Id = msg_send![class!(NSSavePanel), savePanel];
                    let path = ns_string(directory.to_string_lossy().as_ref());
                    let url: Id = msg_send![
                        class!(NSURL),
                        fileURLWithPath: &*path,
                        isDirectory: Bool::YES
                    ];
                    let _: () = msg_send![panel, setDirectoryURL: url];

                    if let Some(suggested_name) = suggested_name {
                        let name_string = ns_string(&suggested_name);
                        let _: () = msg_send![panel, setNameFieldStringValue: &*name_string];
                    }

                    let done_tx = Cell::new(Some(done_tx));
                    let block = RcBlock::new(move |response: NSModalResponse| {
                        let mut result = None;
                        if response == NSModalResponseOK {
                            let url: Id = msg_send![panel, URL];
                            let is_file_url: bool = msg_send![url, isFileURL];
                            if is_file_url {
                                result = ns_url_to_path(url).ok().map(|mut result| {
                                    let Some(filename) = result.file_name() else {
                                        return result;
                                    };
                                    let chunks = filename
                                        .as_bytes()
                                        .split(|&b| b == b'.')
                                        .collect::<Vec<_>>();

                                    // https://github.com/zed-industries/zed/issues/16969
                                    // Workaround a bug in macOS Sequoia that adds an extra file-extension
                                    // sometimes. e.g. `a.sql` becomes `a.sql.s` or `a.txtx` becomes `a.txtx.txt`
                                    //
                                    // This is conditional on OS version because I'd like to get rid of it, so that
                                    // you can manually create a file called `a.sql.s`. That said it seems better
                                    // to break that use-case than breaking `a.sql`.
                                    if chunks.len() == 3
                                        && chunks[1].starts_with(chunks[2])
                                        && Self::os_version() >= Version::new(15, 0, 0)
                                    {
                                        let new_filename = OsStr::from_bytes(
                                            &filename.as_bytes()
                                                [..chunks[0].len() + 1 + chunks[1].len()],
                                        )
                                        .to_owned();
                                        result.set_file_name(&new_filename);
                                    }
                                    result
                                })
                            }
                        }

                        if let Some(done_tx) = done_tx.take() {
                            let _ = done_tx.send(Ok(result));
                        }
                    });
                    let _: () = msg_send![panel, beginWithCompletionHandler: &*block];
                }
            })
            .detach();

        done_rx
    }

    fn can_select_mixed_files_and_dirs(&self) -> bool {
        true
    }

    fn reveal_path(&self, path: &Path) {
        let path = path.to_path_buf();
        self.0
            .lock()
            .background_executor
            .spawn(async move {
                unsafe {
                    let full_path = ns_string(path.to_str().unwrap_or(""));
                    let root_full_path = ns_string("");
                    let workspace: Id = msg_send![class!(NSWorkspace), sharedWorkspace];
                    let _: Bool = msg_send![
                        workspace,
                        selectFile: &*full_path,
                        inFileViewerRootedAtPath: &*root_full_path
                    ];
                }
            })
            .detach();
    }

    fn open_with_system(&self, path: &Path) {
        let path = path.to_owned();
        self.0
            .lock()
            .background_executor
            .spawn(async move {
                if let Some(mut child) = smol::process::Command::new("open")
                    .arg("--")
                    .arg(path)
                    .spawn()
                    .context("invoking open command")
                    .log_err()
                {
                    child.status().await.log_err();
                }
            })
            .detach();
    }

    fn on_quit(&self, callback: Box<dyn FnMut()>) {
        self.0.lock().quit = Some(callback);
    }

    fn on_reopen(&self, callback: Box<dyn FnMut()>) {
        self.0.lock().reopen = Some(callback);
    }

    fn on_keyboard_layout_change(&self, callback: Box<dyn FnMut()>) {
        self.0.lock().on_keyboard_layout_change = Some(callback);
    }

    fn set_mac_activation_policy(&self, policy: MacActivationPolicy) {
        self.0.lock().activation_policy = Some(policy);
    }

    fn set_window_appearance(&self, appearance: Option<WindowAppearance>) {
        unsafe {
            let app: Id = msg_send![APP_CLASS, sharedApplication];
            match appearance {
                None => {
                    let _: () = msg_send![app, setAppearance: NIL];
                }
                Some(appearance) => {
                    let name = match appearance {
                        WindowAppearance::Light => NSAppearanceNameAqua,
                        WindowAppearance::Dark => NSAppearanceNameDarkAqua,
                        WindowAppearance::VibrantLight => NSAppearanceNameVibrantLight,
                        WindowAppearance::VibrantDark => NSAppearanceNameVibrantDark,
                    };
                    let ns_appearance = NSAppearance::appearanceNamed(name);
                    let ptr: Id = ns_appearance
                        .as_ref()
                        .map_or(NIL, |appearance| Retained::as_ptr(appearance) as Id);
                    let _: () = msg_send![app, setAppearance: ptr];
                }
            }
        }
    }

    fn on_system_wake(&self, callback: Box<dyn FnMut()>) {
        let should_register = {
            let mut state = self.0.lock();
            state.on_system_wake = Some(callback);
            !state.system_wake_observer_registered
        };
        if should_register {
            unsafe {
                let app: Id = msg_send![APP_CLASS, sharedApplication];
                let delegate: Id = msg_send![app, delegate];
                if !delegate.is_null() {
                    let mut state = self.0.lock();
                    if !state.system_wake_observer_registered {
                        register_system_wake_observer(delegate);
                        state.system_wake_observer_registered = true;
                    }
                }
            }
        }
    }

    fn supports_haptic_feedback(&self) -> bool {
        self.0.lock().haptics.supported()
    }

    fn play_haptic_feedback(&self, style: HapticFeedbackStyle) {
        self.0.lock().haptics.play(style);
    }

    fn on_app_menu_action(&self, callback: Box<dyn FnMut(&dyn Action)>) {
        self.0.lock().menu_command = Some(callback);
    }

    fn on_will_open_app_menu(&self, callback: Box<dyn FnMut()>) {
        self.0.lock().will_open_menu = Some(callback);
    }

    fn on_validate_app_menu_command(&self, callback: Box<dyn FnMut(&dyn Action) -> bool>) {
        self.0.lock().validate_menu_command = Some(callback);
    }

    fn keyboard_layout(&self) -> Box<dyn PlatformKeyboardLayout> {
        Box::new(MacKeyboardLayout::new())
    }

    fn keyboard_mapper(&self) -> Rc<dyn PlatformKeyboardMapper> {
        self.0.lock().keyboard_mapper.clone()
    }

    fn app_path(&self) -> Result<PathBuf> {
        unsafe {
            let bundle: Id = msg_send![class!(NSBundle), mainBundle];
            anyhow::ensure!(!bundle.is_null(), "app is not running inside a bundle");
            let bundle_path: Id = msg_send![bundle, bundlePath];
            Ok(path_from_objc(bundle_path))
        }
    }

    fn set_menus(&self, menus: Vec<Menu>, keymap: &Keymap) {
        unsafe {
            let app: Id = msg_send![APP_CLASS, sharedApplication];
            let delegate: Id = msg_send![app, delegate];
            let mut state = self.0.lock();
            let actions = &mut state.menu_actions;
            let menu = self.create_menu_bar(&menus, delegate, actions, keymap);
            drop(state);
            let _: () = msg_send![app, setMainMenu: menu];
        }
        self.0.lock().menus = Some(menus.into_iter().map(|menu| menu.owned()).collect());
    }

    fn get_menus(&self) -> Option<Vec<OwnedMenu>> {
        self.0.lock().menus.clone()
    }

    fn set_dock_menu(&self, menu: Vec<MenuItem>, keymap: &Keymap) {
        unsafe {
            let app: Id = msg_send![APP_CLASS, sharedApplication];
            let delegate: Id = msg_send![app, delegate];
            let mut state = self.0.lock();
            let actions = &mut state.menu_actions;
            let new = self.create_dock_menu(menu, delegate, actions, keymap);
            if let Some(old) = state.dock_menu.replace(new) {
                CFRelease(old as _)
            }
        }
    }

    fn add_recent_document(&self, path: &Path) {
        if let Some(path_str) = path.to_str() {
            unsafe {
                let document_controller: Id =
                    msg_send![class!(NSDocumentController), sharedDocumentController];
                let path = ns_string(path_str);
                let url: Id = msg_send![class!(NSURL), fileURLWithPath: &*path];
                let _: () = msg_send![document_controller, noteNewRecentDocumentURL: url];
            }
        }
    }

    fn path_for_auxiliary_executable(&self, name: &str) -> Result<PathBuf> {
        unsafe {
            let bundle: Id = msg_send![class!(NSBundle), mainBundle];
            anyhow::ensure!(!bundle.is_null(), "app is not running inside a bundle");
            let name = ns_string(name);
            let url: Id = msg_send![bundle, URLForAuxiliaryExecutable: &*name];
            anyhow::ensure!(!url.is_null(), "resource not found");
            ns_url_to_path(url)
        }
    }

    /// Match cursor style to one of the styles available
    /// in macOS's [NSCursor](https://developer.apple.com/documentation/appkit/nscursor).
    fn set_cursor_style(&self, style: CursorStyle) {
        unsafe {
            if style == CursorStyle::None {
                let _: () = msg_send![class!(NSCursor), setHiddenUntilMouseMoves: Bool::YES];
                super::window::set_active_window_cursor_style(style);
                return;
            }

            let new_cursor = super::window::ns_cursor_for_style(style);
            let old_cursor: Id = msg_send![class!(NSCursor), currentCursor];
            if new_cursor != NIL && new_cursor != old_cursor {
                let _: () = msg_send![new_cursor, set];
            }
            super::window::set_active_window_cursor_style(style);
        }
    }

    fn hide_cursor_until_mouse_moves(&self) {
        let state = self.0.lock();
        if state.cursor_visible.swap(false, Ordering::AcqRel) {
            objc2_app_kit::NSCursor::setHiddenUntilMouseMoves(true);
        }
    }

    fn is_cursor_visible(&self) -> bool {
        self.0.lock().cursor_visible.load(Ordering::Acquire)
    }

    fn should_auto_hide_scrollbars(&self) -> bool {
        #[allow(non_upper_case_globals)]
        const NSScrollerStyleOverlay: NSInteger = 1;

        unsafe {
            let style: NSInteger = msg_send![class!(NSScroller), preferredScrollerStyle];
            style == NSScrollerStyleOverlay
        }
    }

    fn write_to_clipboard(&self, item: ClipboardItem) {
        let mut state = self.0.lock();
        let pasteboard = state
            .pasteboard
            .get_or_insert_with(NSPasteboard::generalPasteboard)
            .clone();
        self.write_to_pasteboard(&state, &pasteboard, item);
    }

    fn write_to_find_pasteboard(&self, item: ClipboardItem) {
        let mut state = self.0.lock();
        let pasteboard = state
            .find_pasteboard
            .get_or_insert_with(|| unsafe {
                NSPasteboard::pasteboardWithName(NSPasteboardNameFind)
            })
            .clone();
        self.write_to_pasteboard(&state, &pasteboard, item);
    }

    fn read_from_clipboard(&self) -> Option<ClipboardItem> {
        let mut state = self.0.lock();
        let pasteboard = state
            .pasteboard
            .get_or_insert_with(NSPasteboard::generalPasteboard)
            .clone();
        self.read_item_from_pasteboard(&state, &pasteboard)
    }

    fn read_from_find_pasteboard(&self) -> Option<ClipboardItem> {
        let mut state = self.0.lock();
        let pasteboard = state
            .find_pasteboard
            .get_or_insert_with(|| unsafe {
                NSPasteboard::pasteboardWithName(NSPasteboardNameFind)
            })
            .clone();
        self.read_item_from_pasteboard(&state, &pasteboard)
    }

    fn write_credentials(&self, url: &str, username: &str, password: &[u8]) -> Task<Result<()>> {
        let url = url.to_string();
        let username = username.to_string();
        let password = password.to_vec();
        self.background_executor().spawn(async move {
            unsafe {
                use security::*;

                let url = CFString::from(url.as_str());
                let username = CFString::from(username.as_str());
                let password = CFData::from_buffer(&password);

                // First, check if there are already credentials for the given server. If so, then
                // update the username and password.
                let mut verb = "updating";
                let mut query_attrs = CFMutableDictionary::with_capacity(2);
                query_attrs.set(kSecClass as *const _, kSecClassInternetPassword as *const _);
                query_attrs.set(kSecAttrServer as *const _, url.as_CFTypeRef());

                let mut attrs = CFMutableDictionary::with_capacity(4);
                attrs.set(kSecClass as *const _, kSecClassInternetPassword as *const _);
                attrs.set(kSecAttrServer as *const _, url.as_CFTypeRef());
                attrs.set(kSecAttrAccount as *const _, username.as_CFTypeRef());
                attrs.set(kSecValueData as *const _, password.as_CFTypeRef());

                let mut status = SecItemUpdate(
                    query_attrs.as_concrete_TypeRef(),
                    attrs.as_concrete_TypeRef(),
                );

                // If there were no existing credentials for the given server, then create them.
                if status == errSecItemNotFound {
                    verb = "creating";
                    status = SecItemAdd(attrs.as_concrete_TypeRef(), ptr::null_mut());
                }
                anyhow::ensure!(status == errSecSuccess, "{verb} password failed: {status}");
            }
            Ok(())
        })
    }

    fn read_credentials(&self, url: &str) -> Task<Result<Option<(String, Vec<u8>)>>> {
        let url = url.to_string();
        self.background_executor().spawn(async move {
            let url = CFString::from(url.as_str());
            let cf_true = CFBoolean::true_value().as_CFTypeRef();

            unsafe {
                use security::*;

                // Find any credentials for the given server URL.
                let mut attrs = CFMutableDictionary::with_capacity(5);
                attrs.set(kSecClass as *const _, kSecClassInternetPassword as *const _);
                attrs.set(kSecAttrServer as *const _, url.as_CFTypeRef());
                attrs.set(kSecReturnAttributes as *const _, cf_true);
                attrs.set(kSecReturnData as *const _, cf_true);

                let mut result = CFTypeRef::from(ptr::null());
                let status = SecItemCopyMatching(attrs.as_concrete_TypeRef(), &mut result);
                match status {
                    security::errSecSuccess => {}
                    security::errSecItemNotFound | security::errSecUserCanceled => return Ok(None),
                    _ => anyhow::bail!("reading password failed: {status}"),
                }

                let result = CFType::wrap_under_create_rule(result)
                    .downcast::<CFDictionary>()
                    .context("keychain item was not a dictionary")?;
                let username = result
                    .find(kSecAttrAccount as *const _)
                    .context("account was missing from keychain item")?;
                let username = CFType::wrap_under_get_rule(*username)
                    .downcast::<CFString>()
                    .context("account was not a string")?;
                let password = result
                    .find(kSecValueData as *const _)
                    .context("password was missing from keychain item")?;
                let password = CFType::wrap_under_get_rule(*password)
                    .downcast::<CFData>()
                    .context("password was not a string")?;

                Ok(Some((username.to_string(), password.bytes().to_vec())))
            }
        })
    }

    fn delete_credentials(&self, url: &str) -> Task<Result<()>> {
        let url = url.to_string();

        self.background_executor().spawn(async move {
            unsafe {
                use security::*;

                let url = CFString::from(url.as_str());
                let mut query_attrs = CFMutableDictionary::with_capacity(2);
                query_attrs.set(kSecClass as *const _, kSecClassInternetPassword as *const _);
                query_attrs.set(kSecAttrServer as *const _, url.as_CFTypeRef());

                let status = SecItemDelete(query_attrs.as_concrete_TypeRef());
                anyhow::ensure!(status == errSecSuccess, "delete password failed: {status}");
            }
            Ok(())
        })
    }
}

impl MacPlatform {
    fn write_to_pasteboard(
        &self,
        state: &MacPlatformState,
        pasteboard: &NSPasteboard,
        item: ClipboardItem,
    ) {
        use crate::ClipboardEntry;

        unsafe {
            // We only want to use NSAttributedString if there are multiple entries to write.
            if item.entries.len() <= 1 {
                match item.entries.first() {
                    Some(entry) => match entry {
                        ClipboardEntry::String(string) => {
                            self.write_plaintext_to_pasteboard(state, pasteboard, string);
                        }
                        ClipboardEntry::Image(image) => {
                            self.write_image_to_pasteboard(pasteboard, image);
                        }
                        ClipboardEntry::ExternalPaths(_) => {}
                    },
                    None => {
                        // Writing an empty list of entries just clears the clipboard.
                        pasteboard.clearContents();
                    }
                }
            } else {
                let any_images = false;
                let attributed_string = {
                    let empty = ns_string("");
                    let buf = NSMutableAttributedString::alloc(NIL).init_attributed_string(&empty);

                    for entry in item.entries {
                        if let ClipboardEntry::String(ClipboardString { text, metadata: _ }) = entry
                        {
                            let ns_text = ns_string(&text);
                            let to_append =
                                NSAttributedString::alloc(NIL).init_attributed_string(&ns_text);

                            buf.appendAttributedString_(to_append);
                        }
                    }

                    buf
                };

                pasteboard.clearContents();

                // Only set rich text clipboard types if we actually have 1+ images to include.
                if any_images {
                    let rtfd_data = attributed_string.RTFDFromRange_documentAttributes_(
                        NSRange::new(0, attributed_string.length()),
                        NIL,
                    );
                    if rtfd_data != NIL {
                        let _: bool = msg_send![
                            pasteboard,
                            setData: rtfd_data,
                            forType: NSPasteboardTypeRTFD
                        ];
                    }

                    let rtf_data = attributed_string.RTFFromRange_documentAttributes_(
                        NSRange::new(0, attributed_string.length()),
                        NIL,
                    );
                    if rtf_data != NIL {
                        let _: bool = msg_send![
                            pasteboard,
                            setData: rtf_data,
                            forType: NSPasteboardTypeRTF
                        ];
                    }
                }

                let plain_text = attributed_string.string();
                let _: bool = msg_send![
                    pasteboard,
                    setString: plain_text,
                    forType: NSPasteboardTypeString
                ];
            }
        }
    }

    fn read_item_from_pasteboard(
        &self,
        state: &MacPlatformState,
        pasteboard: &NSPasteboard,
    ) -> Option<ClipboardItem> {
        #[allow(deprecated)]
        let filenames: Id =
            unsafe { msg_send![pasteboard, propertyListForType: NSFilenamesPboardType] };
        if filenames != NIL {
            let count: NSUInteger = unsafe { msg_send![filenames, count] };
            if count > 0 {
                let mut paths = smallvec::SmallVec::new();
                for index in 0..count {
                    let file: Id = unsafe { msg_send![filenames, objectAtIndex: index] };
                    let c_str: *const c_char = unsafe { msg_send![file, UTF8String] };
                    if !c_str.is_null() {
                        let path = unsafe { CStr::from_ptr(c_str) }
                            .to_string_lossy()
                            .into_owned();
                        paths.push(PathBuf::from(path));
                    }
                }
                if !paths.is_empty() {
                    let mut entries = vec![ClipboardEntry::ExternalPaths(ExternalPaths(paths))];
                    if let Some(string_entry) =
                        self.read_string_entry_from_pasteboard(state, pasteboard)
                    {
                        entries.push(string_entry);
                    }
                    return Some(ClipboardItem { entries });
                }
            }
        }

        // First, see if it's a string.
        if let Some(string_entry) = self.read_string_entry_from_pasteboard(state, pasteboard) {
            return Some(ClipboardItem {
                entries: vec![string_entry],
            });
        }

        // If it wasn't a string, try the various supported image types.
        for format in ImageFormat::iter() {
            if let Some(item) = self.try_clipboard_image(pasteboard, format) {
                return Some(item);
            }
        }

        // If it wasn't a string or a supported image type, give up.
        None
    }

    fn read_string_entry_from_pasteboard(
        &self,
        state: &MacPlatformState,
        pasteboard: &NSPasteboard,
    ) -> Option<ClipboardEntry> {
        let string_type = ns_string("public.utf8-plain-text");
        let has_string = pasteboard
            .types()
            .is_some_and(|types| types.iter().any(|kind| kind.isEqualToString(&string_type)));
        if !has_string {
            return None;
        }
        let text_bytes = self.read_from_pasteboard(pasteboard, &string_type)?;
        let text = String::from_utf8_lossy(&text_bytes).to_string();
        let metadata = self
            .read_from_pasteboard(pasteboard, &state.text_hash_pasteboard_type)
            .and_then(|hash_bytes| {
                let hash_bytes = hash_bytes.as_slice().try_into().ok()?;
                let hash = u64::from_be_bytes(hash_bytes);
                let metadata =
                    self.read_from_pasteboard(pasteboard, &state.metadata_pasteboard_type)?;

                if hash == ClipboardString::text_hash(&text) {
                    String::from_utf8(metadata).ok()
                } else {
                    None
                }
            });

        Some(ClipboardEntry::String(ClipboardString { text, metadata }))
    }

    fn write_plaintext_to_pasteboard(
        &self,
        state: &MacPlatformState,
        pasteboard: &NSPasteboard,
        string: &ClipboardString,
    ) {
        pasteboard.clearContents();

        let text_bytes = NSData::with_bytes(string.text.as_bytes());
        pasteboard.setData_forType(Some(&text_bytes), unsafe { NSPasteboardTypeString });

        if let Some(metadata) = string.metadata.as_ref() {
            let hash_bytes = ClipboardString::text_hash(&string.text).to_be_bytes();
            let hash_bytes = NSData::with_bytes(&hash_bytes);
            pasteboard.setData_forType(Some(&hash_bytes), &state.text_hash_pasteboard_type);

            let metadata_bytes = NSData::with_bytes(metadata.as_bytes());
            pasteboard.setData_forType(Some(&metadata_bytes), &state.metadata_pasteboard_type);
        }
    }

    fn write_image_to_pasteboard(&self, pasteboard: &NSPasteboard, image: &Image) {
        pasteboard.clearContents();

        let bytes = NSData::with_bytes(&image.bytes);
        let ut_type: UTType = image.format.into();
        pasteboard.setData_forType(Some(&bytes), ut_type.as_ns_string());
    }

    fn try_clipboard_image(
        &self,
        pasteboard: &NSPasteboard,
        format: ImageFormat,
    ) -> Option<ClipboardItem> {
        let ut_type: UTType = format.into();
        let contains = pasteboard.types().is_some_and(|types| {
            types
                .iter()
                .any(|kind| kind.isEqualToString(ut_type.as_ns_string()))
        });
        if contains {
            let bytes = self.read_from_pasteboard(pasteboard, ut_type.as_ns_string())?;
            let id = hash(&bytes);

            Some(ClipboardItem {
                entries: vec![ClipboardEntry::Image(Image { format, bytes, id })],
            })
        } else {
            None
        }
    }
}

unsafe fn path_from_objc(path: Id) -> PathBuf {
    unsafe {
        let len: NSUInteger = msg_send![path, lengthOfBytesUsingEncoding: NSUTF8StringEncoding];
        let bytes: *const c_char = msg_send![path, UTF8String];
        let path = str::from_utf8(slice::from_raw_parts(bytes.cast::<u8>(), len)).unwrap();
        PathBuf::from(path)
    }
}

unsafe fn get_mac_platform(object: &mut AnyObject) -> &MacPlatform {
    unsafe {
        let platform_ptr: *mut c_void = *get_ivar(object, MAC_PLATFORM_IVAR);
        assert!(!platform_ptr.is_null());
        &*(platform_ptr as *const MacPlatform)
    }
}

unsafe fn register_system_wake_observer(observer: Id) {
    unsafe {
        let workspace: Id = msg_send![class!(NSWorkspace), sharedWorkspace];
        let workspace_center: Id = msg_send![workspace, notificationCenter];
        let _: () = msg_send![
            workspace_center,
            addObserver: observer,
            selector: sel!(onSystemWake:),
            name: NSWorkspaceDidWakeNotification,
            object: NIL
        ];
    }
}

extern "C" fn will_finish_launching(this: &mut AnyObject, _: Sel, _: Id) {
    unsafe {
        let user_defaults: Id = msg_send![class!(NSUserDefaults), standardUserDefaults];

        // The autofill heuristic controller causes slowdown and high CPU usage.
        // We don't know exactly why. This disables the full heuristic controller.
        //
        // Adapted from: https://github.com/ghostty-org/ghostty/pull/8625
        let name = ns_string("NSAutoFillHeuristicControllerEnabled");
        let existing_value: Id = msg_send![user_defaults, objectForKey: &*name];
        if existing_value == NIL {
            let false_value: Id = msg_send![class!(NSNumber), numberWithBool: Bool::NO];
            let _: () = msg_send![user_defaults, setObject: false_value, forKey: &*name];
        }

        let platform = get_mac_platform(this);
        if let Some(policy) = platform.0.lock().activation_policy {
            let app: Id = msg_send![APP_CLASS, sharedApplication];
            let _: bool = msg_send![app, setActivationPolicy: to_ns_activation_policy(policy)];
        }
    }
}

extern "C" fn did_finish_launching(this: &mut AnyObject, _: Sel, _: Id) {
    unsafe {
        let observer: Id = this as *mut AnyObject;
        let platform = get_mac_platform(this);
        if platform.0.lock().activation_policy.is_none() {
            let app: Id = msg_send![APP_CLASS, sharedApplication];
            let _: bool = msg_send![
                app,
                setActivationPolicy: NSApplicationActivationPolicy::Regular
            ];
        }

        let notification_center: Id = msg_send![class!(NSNotificationCenter), defaultCenter];
        let name = ns_string("NSTextInputContextKeyboardSelectionDidChangeNotification");
        let _: () = msg_send![
            notification_center,
            addObserver: observer,
            selector: sel!(onKeyboardLayoutChange:),
            name: &*name,
            object: NIL
        ];

        let should_register_wake = {
            let mut state = platform.0.lock();
            if state.on_system_wake.is_some() && !state.system_wake_observer_registered {
                state.system_wake_observer_registered = true;
                true
            } else {
                false
            }
        };
        if should_register_wake {
            register_system_wake_observer(observer);
        }

        let callback = platform.0.lock().finish_launching.take();
        if let Some(callback) = callback {
            callback();
        }
    }
}

extern "C" fn should_handle_reopen(this: &mut AnyObject, _: Sel, _: Id, has_open_windows: Bool) {
    if !has_open_windows.as_bool() {
        let platform = unsafe { get_mac_platform(this) };
        let mut lock = platform.0.lock();
        if let Some(mut callback) = lock.reopen.take() {
            drop(lock);
            callback();
            platform.0.lock().reopen.get_or_insert(callback);
        }
    }
}

extern "C" fn will_terminate(this: &mut AnyObject, _: Sel, _: Id) {
    let platform = unsafe { get_mac_platform(this) };
    let mut lock = platform.0.lock();
    if let Some(mut callback) = lock.quit.take() {
        drop(lock);
        callback();
        platform.0.lock().quit.get_or_insert(callback);
    }
}

extern "C" fn on_keyboard_layout_change(this: &mut AnyObject, _: Sel, _: Id) {
    let platform = unsafe { get_mac_platform(this) };
    let mut lock = platform.0.lock();
    let keyboard_layout = MacKeyboardLayout::new();
    lock.keyboard_mapper = Rc::new(MacKeyboardMapper::new(keyboard_layout.id()));
    if let Some(mut callback) = lock.on_keyboard_layout_change.take() {
        drop(lock);
        callback();
        platform
            .0
            .lock()
            .on_keyboard_layout_change
            .get_or_insert(callback);
    }
}

extern "C" fn on_system_wake(this: &mut AnyObject, _: Sel, _: Id) {
    unsafe {
        let platform_ptr: *mut c_void = *get_ivar(this, MAC_PLATFORM_IVAR);
        if platform_ptr.is_null() {
            return;
        }
        dispatch2::DispatchQueue::main().exec_async_f(platform_ptr, run_system_wake);
    }

    extern "C" fn run_system_wake(platform_ptr: *mut c_void) {
        let platform = unsafe { &*(platform_ptr as *const MacPlatform) };
        let mut lock = platform.0.lock();
        if let Some(mut callback) = lock.on_system_wake.take() {
            drop(lock);
            callback();
            platform.0.lock().on_system_wake.get_or_insert(callback);
        }
    }
}

extern "C" fn open_urls(this: &mut AnyObject, _: Sel, _: Id, urls: Id) {
    let urls = unsafe {
        let count: NSUInteger = msg_send![urls, count];
        (0..count)
            .filter_map(|i| {
                let url: Id = msg_send![urls, objectAtIndex: i];
                let abs: Id = msg_send![url, absoluteString];
                let cstr: *const c_char = msg_send![abs, UTF8String];
                match CStr::from_ptr(cstr).to_str() {
                    Ok(string) => Some(string.to_string()),
                    Err(err) => {
                        log::error!("error converting path to string: {}", err);
                        None
                    }
                }
            })
            .collect::<Vec<_>>()
    };
    let platform = unsafe { get_mac_platform(this) };
    let mut lock = platform.0.lock();
    if let Some(mut callback) = lock.open_urls.take() {
        drop(lock);
        callback(urls);
        platform.0.lock().open_urls.get_or_insert(callback);
    }
}

extern "C" fn handle_menu_item(this: &mut AnyObject, _: Sel, item: Id) {
    unsafe {
        let platform = get_mac_platform(this);
        let mut lock = platform.0.lock();
        if let Some(mut callback) = lock.menu_command.take() {
            let tag: NSInteger = msg_send![item, tag];
            let index = tag as usize;
            if let Some(entry) = lock.menu_actions.get(index)
                && !entry.disabled
            {
                let action = entry.action.boxed_clone();
                drop(lock);
                callback(&*action);
            }
            platform.0.lock().menu_command.get_or_insert(callback);
        }
    }
}

extern "C" fn validate_menu_item(this: &mut AnyObject, _: Sel, item: Id) -> Bool {
    unsafe {
        let mut result = false;
        let platform = get_mac_platform(this);
        let mut lock = platform.0.lock();
        if let Some(mut callback) = lock.validate_menu_command.take() {
            let tag: NSInteger = msg_send![item, tag];
            let index = tag as usize;
            if let Some(entry) = lock.menu_actions.get(index) {
                if entry.disabled {
                    lock.validate_menu_command.get_or_insert(callback);
                    return Bool::NO;
                }
                let action = entry.action.boxed_clone();
                drop(lock);
                result = callback(action.as_ref());
            }
            platform
                .0
                .lock()
                .validate_menu_command
                .get_or_insert(callback);
        }
        Bool::new(result)
    }
}

extern "C" fn menu_will_open(this: &mut AnyObject, _: Sel, _: Id) {
    unsafe {
        let platform = get_mac_platform(this);
        let mut lock = platform.0.lock();
        if let Some(mut callback) = lock.will_open_menu.take() {
            drop(lock);
            callback();
            platform.0.lock().will_open_menu.get_or_insert(callback);
        }
    }
}

extern "C" fn handle_dock_menu(this: &mut AnyObject, _: Sel, _: Id) -> Id {
    unsafe {
        let platform = get_mac_platform(this);
        let state = platform.0.lock();
        state.dock_menu.unwrap_or(NIL)
    }
}

unsafe fn ns_url_to_path(url: Id) -> Result<PathBuf> {
    unsafe {
        let path: *const c_char = msg_send![url, fileSystemRepresentation];
        anyhow::ensure!(!path.is_null(), "url is not a file path: {}", {
            let abs: Id = msg_send![url, absoluteString];
            let cstr: *const c_char = msg_send![abs, UTF8String];
            CStr::from_ptr(cstr).to_string_lossy()
        });
        Ok(PathBuf::from(OsStr::from_bytes(
            CStr::from_ptr(path).to_bytes(),
        )))
    }
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    pub(super) fn TISCopyCurrentKeyboardLayoutInputSource() -> *mut AnyObject;
    pub(super) fn TISGetInputSourceProperty(
        inputSource: *mut AnyObject,
        propertyKey: *const c_void,
    ) -> *mut AnyObject;

    pub(super) fn UCKeyTranslate(
        keyLayoutPtr: *const ::std::os::raw::c_void,
        virtualKeyCode: u16,
        keyAction: u16,
        modifierKeyState: u32,
        keyboardType: u32,
        keyTranslateOptions: u32,
        deadKeyState: *mut u32,
        maxStringLength: usize,
        actualStringLength: *mut usize,
        unicodeString: *mut u16,
    ) -> u32;
    pub(super) fn LMGetKbdType() -> u16;
    pub(super) static kTISPropertyUnicodeKeyLayoutData: CFStringRef;
    pub(super) static kTISPropertyInputSourceID: CFStringRef;
    pub(super) static kTISPropertyLocalizedName: CFStringRef;
}

mod security {
    #![allow(non_upper_case_globals)]
    use super::*;

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        pub static kSecClass: CFStringRef;
        pub static kSecClassInternetPassword: CFStringRef;
        pub static kSecAttrServer: CFStringRef;
        pub static kSecAttrAccount: CFStringRef;
        pub static kSecValueData: CFStringRef;
        pub static kSecReturnAttributes: CFStringRef;
        pub static kSecReturnData: CFStringRef;

        pub fn SecItemAdd(attributes: CFDictionaryRef, result: *mut CFTypeRef) -> OSStatus;
        pub fn SecItemUpdate(query: CFDictionaryRef, attributes: CFDictionaryRef) -> OSStatus;
        pub fn SecItemDelete(query: CFDictionaryRef) -> OSStatus;
        pub fn SecItemCopyMatching(query: CFDictionaryRef, result: *mut CFTypeRef) -> OSStatus;
    }

    pub const errSecSuccess: OSStatus = 0;
    pub const errSecUserCanceled: OSStatus = -128;
    pub const errSecItemNotFound: OSStatus = -25300;
}

impl From<ImageFormat> for UTType {
    fn from(value: ImageFormat) -> Self {
        match value {
            ImageFormat::Png => Self::png(),
            ImageFormat::Jpeg => Self::jpeg(),
            ImageFormat::Tiff => Self::tiff(),
            ImageFormat::Webp => Self::webp(),
            ImageFormat::Gif => Self::gif(),
            ImageFormat::Bmp => Self::bmp(),
            ImageFormat::Svg => Self::svg(),
            ImageFormat::Ico => Self::ico(),
        }
    }
}

// See https://developer.apple.com/documentation/uniformtypeidentifiers/uttype-swift.struct/
struct UTType(Retained<NSString>);

impl UTType {
    pub fn png() -> Self {
        // https://developer.apple.com/documentation/uniformtypeidentifiers/uttype-swift.struct/png
        Self(unsafe { NSPasteboardTypePNG }.copy())
    }

    pub fn jpeg() -> Self {
        // https://developer.apple.com/documentation/uniformtypeidentifiers/uttype-swift.struct/jpeg
        Self(ns_string("public.jpeg"))
    }

    pub fn gif() -> Self {
        // https://developer.apple.com/documentation/uniformtypeidentifiers/uttype-swift.struct/gif
        Self(ns_string("com.compuserve.gif"))
    }

    pub fn webp() -> Self {
        // https://developer.apple.com/documentation/uniformtypeidentifiers/uttype-swift.struct/webp
        Self(ns_string("org.webmproject.webp"))
    }

    pub fn bmp() -> Self {
        // https://developer.apple.com/documentation/uniformtypeidentifiers/uttype-swift.struct/bmp
        Self(ns_string("com.microsoft.bmp"))
    }

    pub fn svg() -> Self {
        // https://developer.apple.com/documentation/uniformtypeidentifiers/uttype-swift.struct/svg
        Self(ns_string("public.svg-image"))
    }

    pub fn ico() -> Self {
        // https://developer.apple.com/documentation/uniformtypeidentifiers/uttype-swift.struct/ico
        Self(ns_string("com.microsoft.ico"))
    }

    pub fn tiff() -> Self {
        // https://developer.apple.com/documentation/uniformtypeidentifiers/uttype-swift.struct/tiff
        Self(unsafe { NSPasteboardTypeTIFF }.copy())
    }

    fn as_ns_string(&self) -> &NSString {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use crate::ClipboardItem;

    use super::*;

    #[test]
    fn test_clipboard() {
        // Создаём платформу внутри отдельного autoreleasepool, чтобы убедиться,
        // что `NSPasteboard` удерживается (`Retained`) после дренирования пула.
        let platform = autoreleasepool(|_| build_platform());
        assert_eq!(platform.read_from_clipboard(), None);

        let empty = ClipboardItem::new_string(String::new());
        platform.write_to_clipboard(empty.clone());
        assert_eq!(platform.read_from_clipboard(), Some(empty));

        let item = ClipboardItem::new_string("1".to_string());
        platform.write_to_clipboard(item.clone());
        assert_eq!(platform.read_from_clipboard(), Some(item));

        let item = ClipboardItem {
            entries: vec![ClipboardEntry::String(
                ClipboardString::new("2".to_string()).with_json_metadata(vec![3, 4]),
            )],
        };
        platform.write_to_clipboard(item.clone());
        assert_eq!(platform.read_from_clipboard(), Some(item));

        let text_from_other_app = "text from other app";
        let bytes = NSData::with_bytes(text_from_other_app.as_bytes());
        platform
            .0
            .lock()
            .pasteboard
            .as_ref()
            .expect("test pasteboard initialized")
            .setData_forType(Some(&bytes), unsafe { NSPasteboardTypeString });
        assert_eq!(
            platform.read_from_clipboard(),
            Some(ClipboardItem::new_string(text_from_other_app.to_string()))
        );

        let find_item = ClipboardItem::new_string("needle".to_string());
        platform.write_to_find_pasteboard(find_item.clone());
        assert_eq!(platform.read_from_find_pasteboard(), Some(find_item));
    }

    #[test]
    fn mac_platform_only_skips_initial_open_draw_for_visible_native_windows() {
        assert!(!should_draw_mac_window_on_open(false, true));
        assert!(should_draw_mac_window_on_open(false, false));
        assert!(should_draw_mac_window_on_open(true, true));
        assert!(should_draw_mac_window_on_open(true, false));
    }

    #[test]
    fn macos_notification_bundle_guard_rejects_unbundled_test_binary() {
        // В тестовом бинаре вне `.app` бандла guard обязан вернуть ошибку,
        // не вызывая `UNUserNotificationCenter::currentNotificationCenter` (иначе SIGABRT).
        assert!(ensure_macos_app_bundle().is_err());
    }

    fn build_platform() -> MacPlatform {
        let platform = MacPlatform::new(false);
        let mut state = platform.0.lock();
        state.pasteboard = Some(NSPasteboard::pasteboardWithUniqueName());
        state.find_pasteboard = Some(NSPasteboard::pasteboardWithUniqueName());
        drop(state);
        platform
    }
}

#[link(name = "UserNotifications", kind = "framework")]
unsafe extern "C" {}

fn should_draw_mac_window_on_open(headless: bool, show: bool) -> bool {
    !show || headless
}

fn ensure_macos_app_bundle() -> Result<()> {
    unsafe {
        let bundle: Id = msg_send![class!(NSBundle), mainBundle];
        if bundle == NIL {
            anyhow::bail!("macOS system notifications require running from a .app bundle");
        }
        let bundle_id: Id = msg_send![bundle, bundleIdentifier];
        if bundle_id == NIL {
            anyhow::bail!(
                "macOS system notifications require a .app bundle with CFBundleIdentifier"
            );
        }
        let bundle_path: Id = msg_send![bundle, bundlePath];
        if bundle_path == NIL {
            anyhow::bail!("macOS system notifications require a valid .app bundle path");
        }
        let path = path_from_objc(bundle_path);
        if path.extension().and_then(|ext| ext.to_str()) != Some("app") {
            anyhow::bail!(
                "macOS system notifications require running from a .app bundle (got {})",
                path.display()
            );
        }
        Ok(())
    }
}
