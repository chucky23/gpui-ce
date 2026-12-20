use super::{
    BoolExt, Id, MacKeyboardLayout, MacKeyboardMapper, NIL,
    attributed_string::{NSAttributedString, NSMutableAttributedString},
    events::key_to_native,
    get_ivar, ns_string, renderer, set_ivar,
};
use crate::{
    Action, AnyWindowHandle, BackgroundExecutor, ClipboardEntry, ClipboardItem, ClipboardString,
    CursorStyle, ForegroundExecutor, Image, ImageFormat, KeyContext, Keymap, MacDispatcher,
    MacDisplay, MacWindow, Menu, MenuItem, OsMenu, OwnedMenu, PathPromptOptions, Platform,
    PlatformDisplay, PlatformKeyboardLayout, PlatformKeyboardMapper, PlatformTextSystem,
    PlatformWindow, Result, SystemMenuType, Task, WindowAppearance, WindowParams, hash,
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
use objc2_app_kit::{
    NSApplicationActivationPolicy, NSControlStateValueOn, NSEventModifierFlags, NSModalResponse,
    NSModalResponseOK, NSPasteboardTypePNG, NSPasteboardTypeRTF, NSPasteboardTypeRTFD,
    NSPasteboardTypeString, NSPasteboardTypeTIFF,
};
use objc2_foundation::{NSCopying, NSInteger, NSProcessInfo, NSRange, NSString, NSUInteger};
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
    sync::{Arc, OnceLock},
};
use strum::IntoEnumIterator;
use util::{
    ResultExt,
    command::{new_smol_command, new_std_command},
};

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

pub(crate) struct MacPlatform(Mutex<MacPlatformState>);

pub(crate) struct MacPlatformState {
    background_executor: BackgroundExecutor,
    foreground_executor: ForegroundExecutor,
    text_system: Arc<dyn PlatformTextSystem>,
    renderer_context: renderer::Context,
    headless: bool,
    #[cfg(feature = "testing-hooks")]
    activation_policy: crate::testing_hooks::MacActivationPolicy,
    pasteboard: Id,
    text_hash_pasteboard_type: Retained<NSString>,
    metadata_pasteboard_type: Retained<NSString>,
    reopen: Option<Box<dyn FnMut()>>,
    on_keyboard_layout_change: Option<Box<dyn FnMut()>>,
    quit: Option<Box<dyn FnMut()>>,
    menu_command: Option<Box<dyn FnMut(&dyn Action)>>,
    validate_menu_command: Option<Box<dyn FnMut(&dyn Action) -> bool>>,
    will_open_menu: Option<Box<dyn FnMut()>>,
    menu_actions: Vec<Box<dyn Action>>,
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
        #[cfg(feature = "testing-hooks")]
        {
            Self::new_with_activation_policy(
                headless,
                crate::testing_hooks::MacActivationPolicy::Regular,
            )
        }
        #[cfg(not(feature = "testing-hooks"))]
        {
            Self::build_platform(headless)
        }
    }

    #[cfg(feature = "testing-hooks")]
    pub(crate) fn new_with_activation_policy(
        headless: bool,
        activation_policy: crate::testing_hooks::MacActivationPolicy,
    ) -> Self {
        let platform = Self::build_platform(headless);
        platform.0.lock().activation_policy = activation_policy;
        platform
    }

    fn build_platform(headless: bool) -> Self {
        let dispatcher = Arc::new(MacDispatcher);

        #[cfg(feature = "font-kit")]
        let text_system = Arc::new(crate::MacTextSystem::new());

        #[cfg(not(feature = "font-kit"))]
        let text_system = Arc::new(crate::NoopTextSystem::new());

        let keyboard_layout = MacKeyboardLayout::new();
        let keyboard_mapper = Rc::new(MacKeyboardMapper::new(keyboard_layout.id()));

        Self(Mutex::new(MacPlatformState {
            headless,
            #[cfg(feature = "testing-hooks")]
            activation_policy: crate::testing_hooks::MacActivationPolicy::Regular,
            text_system,
            background_executor: BackgroundExecutor::new(dispatcher.clone()),
            foreground_executor: ForegroundExecutor::new(dispatcher),
            renderer_context: renderer::Context::default(),
            pasteboard: unsafe { msg_send![class!(NSPasteboard), generalPasteboard] },
            text_hash_pasteboard_type: ns_string("zed-text-hash"),
            metadata_pasteboard_type: ns_string("zed-metadata"),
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
            menus: None,
            keyboard_mapper,
        }))
    }

    unsafe fn read_from_pasteboard(&self, pasteboard: Id, kind: &NSString) -> Option<&[u8]> {
        unsafe {
            let data: Id = msg_send![pasteboard, dataForType: kind];
            if data == NIL {
                None
            } else {
                let bytes: *const c_void = msg_send![data, bytes];
                let length: NSUInteger = msg_send![data, length];
                Some(slice::from_raw_parts(bytes.cast::<u8>(), length))
            }
        }
    }

    unsafe fn create_menu_bar(
        &self,
        menus: &Vec<Menu>,
        delegate: Id,
        actions: &mut Vec<Box<dyn Action>>,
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
        actions: &mut Vec<Box<dyn Action>>,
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
        actions: &mut Vec<Box<dyn Action>>,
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

                    let tag = actions.len() as NSInteger;
                    let _: () = msg_send![item, setTag: tag];
                    actions.push(action.boxed_clone());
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

        use super::dispatcher::{dispatch_get_main_queue, dispatch_sys::dispatch_async_f};

        unsafe {
            dispatch_async_f(dispatch_get_main_queue(), ptr::null_mut(), Some(quit));
        }

        unsafe extern "C" fn quit(_: *mut c_void) {
            unsafe {
                let app: Id = msg_send![class!(NSApplication), sharedApplication];
                let _: () = msg_send![app, terminate: NIL];
            }
        }
    }

    fn restart(&self, _binary_path: Option<PathBuf>) {
        use std::os::unix::process::CommandExt as _;

        let app_pid = std::process::id().to_string();
        let app_path = self
            .app_path()
            .ok()
            // When the app is not bundled, `app_path` returns the
            // directory containing the executable. Disregard this
            // and get the path to the executable itself.
            .and_then(|path| (path.extension()?.to_str()? == "app").then_some(path))
            .unwrap_or_else(|| std::env::current_exe().unwrap());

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
        let renderer_context = self.0.lock().renderer_context.clone();
        Ok(Box::new(MacWindow::open(
            handle,
            options,
            self.foreground_executor(),
            renderer_context,
        )))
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
                if let Some(mut child) = new_smol_command("open")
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
                return;
            }

            let new_cursor: Id = match style {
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

                // Undocumented, private class methods:
                // https://stackoverflow.com/questions/27242353/cocoa-predefined-resize-mouse-cursor
                CursorStyle::ResizeUpLeftDownRight => {
                    msg_send![class!(NSCursor), _windowResizeNorthWestSouthEastCursor]
                }
                CursorStyle::ResizeUpRightDownLeft => {
                    msg_send![class!(NSCursor), _windowResizeNorthEastSouthWestCursor]
                }

                CursorStyle::IBeamCursorForVerticalLayout => {
                    msg_send![class!(NSCursor), IBeamCursorForVerticalLayout]
                }
                CursorStyle::OperationNotAllowed => {
                    msg_send![class!(NSCursor), operationNotAllowedCursor]
                }
                CursorStyle::DragLink => msg_send![class!(NSCursor), dragLinkCursor],
                CursorStyle::DragCopy => msg_send![class!(NSCursor), dragCopyCursor],
                CursorStyle::ContextualMenu => msg_send![class!(NSCursor), contextualMenuCursor],
                CursorStyle::None => unreachable!(),
            };

            let old_cursor: Id = msg_send![class!(NSCursor), currentCursor];
            if new_cursor != old_cursor {
                let _: () = msg_send![new_cursor, set];
            }
        }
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
        use crate::ClipboardEntry;

        unsafe {
            // We only want to use NSAttributedString if there are multiple entries to write.
            if item.entries.len() <= 1 {
                match item.entries.first() {
                    Some(entry) => match entry {
                        ClipboardEntry::String(string) => {
                            self.write_plaintext_to_clipboard(string);
                        }
                        ClipboardEntry::Image(image) => {
                            self.write_image_to_clipboard(image);
                        }
                        ClipboardEntry::ExternalPaths(_) => {}
                    },
                    None => {
                        // Writing an empty list of entries just clears the clipboard.
                        let state = self.0.lock();
                        let _: NSInteger = msg_send![state.pasteboard, clearContents];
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

                let state = self.0.lock();
                let _: NSInteger = msg_send![state.pasteboard, clearContents];

                // Only set rich text clipboard types if we actually have 1+ images to include.
                if any_images {
                    let rtfd_data = attributed_string.RTFDFromRange_documentAttributes_(
                        NSRange::new(0, attributed_string.length()),
                        NIL,
                    );
                    if rtfd_data != NIL {
                        let _: bool = msg_send![
                            state.pasteboard,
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
                            state.pasteboard,
                            setData: rtf_data,
                            forType: NSPasteboardTypeRTF
                        ];
                    }
                }

                let plain_text = attributed_string.string();
                let _: bool = msg_send![
                    state.pasteboard,
                    setString: plain_text,
                    forType: NSPasteboardTypeString
                ];
            }
        }
    }

    fn read_from_clipboard(&self) -> Option<ClipboardItem> {
        let state = self.0.lock();
        let pasteboard = state.pasteboard;

        // First, see if it's a string.
        unsafe {
            let types: Id = msg_send![pasteboard, types];
            let string_type = ns_string("public.utf8-plain-text");

            let has_string: bool = msg_send![types, containsObject: &*string_type];
            if has_string {
                let data: Id = msg_send![pasteboard, dataForType: &*string_type];
                if data == NIL {
                    return None;
                }
                let raw_bytes: *const c_void = msg_send![data, bytes];
                if raw_bytes.is_null() {
                    // https://developer.apple.com/documentation/foundation/nsdata/1410616-bytes?language=objc
                    // "If the length of the NSData object is 0, this property returns nil."
                    return Some(self.read_string_from_clipboard(&state, &[]));
                } else {
                    let len: NSUInteger = msg_send![data, length];
                    let bytes = slice::from_raw_parts(raw_bytes.cast::<u8>(), len);

                    return Some(self.read_string_from_clipboard(&state, bytes));
                }
            }

            // If it wasn't a string, try the various supported image types.
            for format in ImageFormat::iter() {
                if let Some(item) = try_clipboard_image(pasteboard, format) {
                    return Some(item);
                }
            }
        }

        // If it wasn't a string or a supported image type, give up.
        None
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
    unsafe fn read_string_from_clipboard(
        &self,
        state: &MacPlatformState,
        text_bytes: &[u8],
    ) -> ClipboardItem {
        unsafe {
            let text = String::from_utf8_lossy(text_bytes).to_string();
            let metadata = self
                .read_from_pasteboard(state.pasteboard, &state.text_hash_pasteboard_type)
                .and_then(|hash_bytes| {
                    let hash_bytes = hash_bytes.try_into().ok()?;
                    let hash = u64::from_be_bytes(hash_bytes);
                    let metadata = self
                        .read_from_pasteboard(state.pasteboard, &state.metadata_pasteboard_type)?;

                    if hash == ClipboardString::text_hash(&text) {
                        String::from_utf8(metadata.to_vec()).ok()
                    } else {
                        None
                    }
                });

            ClipboardItem {
                entries: vec![ClipboardEntry::String(ClipboardString { text, metadata })],
            }
        }
    }

    unsafe fn write_plaintext_to_clipboard(&self, string: &ClipboardString) {
        unsafe {
            let state = self.0.lock();
            let _: NSInteger = msg_send![state.pasteboard, clearContents];

            let text_bytes: Id = msg_send![
                class!(NSData),
                dataWithBytes: string.text.as_ptr() as *const c_void,
                length: string.text.len()
            ];
            let _: bool = msg_send![
                state.pasteboard,
                setData: text_bytes,
                forType: NSPasteboardTypeString
            ];

            if let Some(metadata) = string.metadata.as_ref() {
                let hash_bytes = ClipboardString::text_hash(&string.text).to_be_bytes();
                let hash_bytes: Id = msg_send![
                    class!(NSData),
                    dataWithBytes: hash_bytes.as_ptr() as *const c_void,
                    length: hash_bytes.len()
                ];
                let _: bool = msg_send![
                    state.pasteboard,
                    setData: hash_bytes,
                    forType: &*state.text_hash_pasteboard_type
                ];

                let metadata_bytes: Id = msg_send![
                    class!(NSData),
                    dataWithBytes: metadata.as_ptr() as *const c_void,
                    length: metadata.len()
                ];
                let _: bool = msg_send![
                    state.pasteboard,
                    setData: metadata_bytes,
                    forType: &*state.metadata_pasteboard_type
                ];
            }
        }
    }

    unsafe fn write_image_to_clipboard(&self, image: &Image) {
        unsafe {
            let state = self.0.lock();
            let _: NSInteger = msg_send![state.pasteboard, clearContents];

            let bytes: Id = msg_send![
                class!(NSData),
                dataWithBytes: image.bytes.as_ptr() as *const c_void,
                length: image.bytes.len()
            ];
            let ut_type: UTType = image.format.into();
            let _: bool = msg_send![
                state.pasteboard,
                setData: bytes,
                forType: ut_type.as_ns_string()
            ];
        }
    }
}

fn try_clipboard_image(pasteboard: Id, format: ImageFormat) -> Option<ClipboardItem> {
    let ut_type: UTType = format.into();

    unsafe {
        let types: Id = msg_send![pasteboard, types];
        let contains: bool = msg_send![types, containsObject: ut_type.as_ns_string()];
        if contains {
            let data: Id = msg_send![pasteboard, dataForType: ut_type.as_ns_string()];
            if data == NIL {
                None
            } else {
                let raw_bytes: *const c_void = msg_send![data, bytes];
                let len: NSUInteger = msg_send![data, length];
                let bytes = Vec::from(slice::from_raw_parts(raw_bytes.cast::<u8>(), len));
                let id = hash(&bytes);

                Some(ClipboardItem {
                    entries: vec![ClipboardEntry::Image(Image { format, bytes, id })],
                })
            }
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

extern "C" fn will_finish_launching(_this: &mut AnyObject, _: Sel, _: Id) {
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
    }
}

extern "C" fn did_finish_launching(this: &mut AnyObject, _: Sel, _: Id) {
    unsafe {
        let app: Id = msg_send![APP_CLASS, sharedApplication];
        #[cfg(feature = "testing-hooks")]
        let policy = {
            let platform = get_mac_platform(this);
            match platform.0.lock().activation_policy {
                crate::testing_hooks::MacActivationPolicy::Regular => {
                    NSApplicationActivationPolicy::Regular
                }
                crate::testing_hooks::MacActivationPolicy::Prohibited => {
                    NSApplicationActivationPolicy::Prohibited
                }
            }
        };
        #[cfg(not(feature = "testing-hooks"))]
        let policy = NSApplicationActivationPolicy::Regular;
        let _: bool = msg_send![app, setActivationPolicy: policy];

        let notification_center: Id = msg_send![class!(NSNotificationCenter), defaultCenter];
        let name = ns_string("NSTextInputContextKeyboardSelectionDidChangeNotification");
        let _: () = msg_send![
            notification_center,
            addObserver: this as Id,
            selector: sel!(onKeyboardLayoutChange:),
            name: &*name,
            object: NIL
        ];

        let platform = get_mac_platform(this);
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
            if let Some(action) = lock.menu_actions.get(index) {
                let action = action.boxed_clone();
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
            if let Some(action) = lock.menu_actions.get(index) {
                let action = action.boxed_clone();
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
        let platform = build_platform();
        assert_eq!(platform.read_from_clipboard(), None);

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
        unsafe {
            let bytes: Id = msg_send![
                class!(NSData),
                dataWithBytes: text_from_other_app.as_ptr() as *const c_void,
                length: text_from_other_app.len()
            ];
            let _: bool = msg_send![
                platform.0.lock().pasteboard,
                setData: bytes,
                forType: NSPasteboardTypeString
            ];
        }
        assert_eq!(
            platform.read_from_clipboard(),
            Some(ClipboardItem::new_string(text_from_other_app.to_string()))
        );
    }

    fn build_platform() -> MacPlatform {
        let platform = MacPlatform::new(false);
        platform.0.lock().pasteboard =
            unsafe { msg_send![class!(NSPasteboard), pasteboardWithUniqueName] };
        platform
    }
}
