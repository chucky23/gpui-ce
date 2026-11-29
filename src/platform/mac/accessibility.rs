use crate::ForegroundExecutor;
use accesskit::{ActionHandler, ActionRequest, ActivationHandler, Role, TreeUpdate};
use accesskit_macos::Adapter;
use cocoa::{
    base::{id, nil},
    foundation::NSPoint,
};
use objc::{
    class,
    declare::ClassDecl,
    msg_send,
    rc::StrongPtr,
    runtime::{BOOL, NO, Object, Sel},
    sel, sel_impl,
};
use std::{
    cell::RefCell,
    ffi::c_void,
    rc::{Rc, Weak},
};

type ActionCallback = Box<dyn FnMut(ActionRequest)>;

struct InitialTree<'a>(&'a RefCell<Option<TreeUpdate>>);

impl ActivationHandler for InitialTree<'_> {
    fn request_initial_tree(&mut self) -> Option<TreeUpdate> {
        self.0.borrow().clone()
    }
}

struct Actions {
    callback: Weak<RefCell<Option<ActionCallback>>>,
    executor: ForegroundExecutor,
}

impl ActionHandler for Actions {
    fn do_action(&mut self, request: ActionRequest) {
        // Actions can redraw or close the window. Run them after AppKit releases
        // the accessibility tree borrowed during the request.
        let callback = self.callback.clone();
        self.executor
            .spawn(async move {
                if let Some(callback) = callback.upgrade()
                    && let Some(handler) = callback.borrow_mut().as_mut()
                {
                    handler(request);
                }
            })
            .detach();
    }
}

pub(super) struct MacAccessibility {
    adapter: RefCell<Adapter>,
    tree: RefCell<Option<TreeUpdate>>,
    // Clients sometimes read, append to and write back accessibilityChildren. Keep only weak
    // identities so a write cannot pin an AccessKit node as a native child after it is unmounted.
    issued_children: StrongPtr,
    callback: Rc<RefCell<Option<ActionCallback>>>,
}

impl MacAccessibility {
    /// The view must be live, on the main thread, and not yet shown or focused.
    pub(super) unsafe fn new(view: *mut c_void, executor: ForegroundExecutor) -> Rc<Self> {
        let tree = RefCell::new(None);
        let callback = Rc::new(RefCell::new(None));
        let actions = Actions {
            callback: Rc::downgrade(&callback),
            executor,
        };
        let adapter = unsafe { Adapter::new(view, false, actions) };
        let issued_children =
            unsafe { StrongPtr::retain(msg_send![class!(NSHashTable), weakObjectsHashTable]) };
        Rc::new(Self {
            adapter: RefCell::new(adapter),
            issued_children,
            tree,
            callback,
        })
    }

    pub(super) fn on_action(&self, handler: ActionCallback) {
        self.callback.replace(Some(handler));
    }

    pub(super) fn update(&self, mut tree: TreeUpdate) {
        // accesskit_macos 0.26 exposes Heading as "Heading", which AppKit
        // does not recognize. DocSubtitle maps to AXHeading in this adapter.
        // The platform copy also carries the level as a numeric AXValue.
        for (_, node) in &mut tree.nodes {
            if node.role() == Role::Heading {
                node.set_role(Role::DocSubtitle);
                if let Some(level) = node.level() {
                    node.set_numeric_value(level as f64);
                }
            }
        }
        if self.tree.borrow().as_ref() == Some(&tree) {
            return;
        }
        self.tree.replace(Some(tree.clone()));
        let events = self.adapter.borrow_mut().update_if_active(|| tree);
        if let Some(events) = events {
            events.raise();
        }
    }

    pub(super) fn set_window_focus(&self, focused: bool) {
        let events = self.adapter.borrow_mut().update_view_focus_state(focused);
        if let Some(events) = events {
            events.raise();
        }
    }
}

const ACCESSIBILITY_IVAR: &str = "gpuiAccessibility";

pub(super) unsafe fn register(decl: &mut ClassDecl) {
    unsafe {
        decl.add_ivar::<*const c_void>(ACCESSIBILITY_IVAR);
        decl.add_method(
            sel!(accessibilityChildren),
            children as extern "C" fn(&Object, Sel) -> id,
        );
        decl.add_method(
            sel!(setAccessibilityChildren:),
            set_children as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(accessibilityFocusedUIElement),
            focus as extern "C" fn(&Object, Sel) -> id,
        );
        decl.add_method(
            sel!(accessibilityHitTest:),
            hit_test as extern "C" fn(&Object, Sel, NSPoint) -> id,
        );
    }
}

pub(super) unsafe fn attach(view: id, bridge: Rc<MacAccessibility>) {
    unsafe { (*view).set_ivar(ACCESSIBILITY_IVAR, Rc::into_raw(bridge).cast::<c_void>()) }
}

pub(super) unsafe fn detach(view: &mut Object) {
    // NSView may ask for its children again during teardown.
    let pointer: *const c_void =
        unsafe { std::mem::replace(view.get_mut_ivar(ACCESSIBILITY_IVAR), std::ptr::null()) };
    if !pointer.is_null() {
        unsafe { drop(Rc::from_raw(pointer.cast::<MacAccessibility>())) }
    }
}

fn bridge(view: &Object) -> Option<&MacAccessibility> {
    // The view retains this reference until dealloc. AppKit invokes these methods and GPUI
    // destroys the view on the main thread. During NSView initialization the ivar is null.
    unsafe {
        (*view.get_ivar::<*const c_void>(ACCESSIBILITY_IVAR))
            .cast::<MacAccessibility>()
            .as_ref()
    }
}

extern "C" fn children(view: &Object, _: Sel) -> id {
    unsafe {
        let native: id = msg_send![super(view, class!(NSView)), accessibilityChildren];
        let Some(bridge) = bridge(view) else {
            return native;
        };
        let semantic: id = bridge
            .adapter
            .borrow_mut()
            .view_children(&mut InitialTree(&bridge.tree))
            .cast();
        let count: usize = msg_send![semantic, count];
        for index in 0..count {
            let item: id = msg_send![semantic, objectAtIndex: index];
            let _: () = msg_send![*bridge.issued_children, addObject: item];
        }
        if native.is_null() {
            semantic
        } else if count == 0 {
            native
        } else {
            msg_send![native, arrayByAddingObjectsFromArray: semantic]
        }
    }
}

extern "C" fn set_children(view: &Object, _: Sel, children: id) {
    unsafe {
        let Some(bridge) = bridge(view) else {
            let _: () = msg_send![super(view, class!(NSView)), setAccessibilityChildren: children];
            return;
        };
        if children.is_null() {
            let _: () = msg_send![super(view, class!(NSView)), setAccessibilityChildren: nil];
            return;
        }
        let native: id = msg_send![class!(NSMutableArray), array];
        let count: usize = msg_send![children, count];
        for index in 0..count {
            let item: id = msg_send![children, objectAtIndex: index];
            let owned: BOOL = msg_send![*bridge.issued_children, containsObject: item];
            if owned == NO {
                let _: () = msg_send![native, addObject: item];
            }
        }
        let _: () = msg_send![super(view, class!(NSView)), setAccessibilityChildren: native];
    }
}

extern "C" fn focus(view: &Object, _: Sel) -> id {
    unsafe {
        if let Some(bridge) = bridge(view) {
            let focused: id = bridge
                .adapter
                .borrow_mut()
                .focus(&mut InitialTree(&bridge.tree))
                .cast();
            if !focused.is_null() {
                return focused;
            }
        }
        msg_send![super(view, class!(NSView)), accessibilityFocusedUIElement]
    }
}

extern "C" fn hit_test(view: &Object, _: Sel, point: NSPoint) -> id {
    unsafe {
        let native: id = msg_send![super(view, class!(NSView)), accessibilityHitTest: point];
        if !native.is_null() && !std::ptr::eq(native, view) {
            return native;
        }
        if let Some(bridge) = bridge(view) {
            return bridge
                .adapter
                .borrow_mut()
                .hit_test(
                    accesskit_macos::NSPoint::new(point.x, point.y),
                    &mut InitialTree(&bridge.tree),
                )
                .cast();
        }
        native
    }
}
