use super::{Id, NIL, get_ivar, get_ivar_mut, set_ivar};
use crate::ForegroundExecutor;
use accesskit::{ActionHandler, ActionRequest, ActivationHandler, Role, TreeUpdate};
use accesskit_macos::Adapter;
use objc2::{
    class, msg_send,
    rc::Retained,
    runtime::{AnyObject, Bool, ClassBuilder, Sel},
    sel,
};
use objc2_foundation::NSPoint;
use std::{
    cell::{Cell, RefCell},
    ffi::{CStr, c_void},
    rc::{Rc, Weak},
};

type ActionCallback = Box<dyn FnMut(ActionRequest)>;
type ActivateCallback = Box<dyn FnMut()>;

struct InitialTree<'a>(&'a MacAccessibility);

impl ActivationHandler for InitialTree<'_> {
    fn request_initial_tree(&mut self) -> Option<TreeUpdate> {
        let was_active = self.0.active.replace(true);
        if !was_active {
            // Запрашиваем перерисовку асинхронно, чтобы не вызывать `window.refresh()`
            // внутри активного заимствования `adapter.borrow_mut()`.
            let callback = Rc::downgrade(&self.0.on_activate);
            self.0
                .executor
                .spawn(async move {
                    if let Some(callback) = callback.upgrade()
                        && let Some(handler) = callback.borrow_mut().as_mut()
                    {
                        handler();
                    }
                })
                .detach();
        }
        Some(self.0.tree.borrow().clone().unwrap_or_else(|| {
            let root = accesskit::NodeId(0);
            TreeUpdate {
                nodes: vec![(root, accesskit::Node::new(Role::Window))],
                tree: Some(accesskit::Tree::new(root)),
                tree_id: accesskit::TreeId::ROOT,
                focus: root,
            }
        }))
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
    active: Cell<bool>,
    on_activate: Rc<RefCell<Option<ActivateCallback>>>,
    executor: ForegroundExecutor,
    // Clients sometimes read, append to and write back accessibilityChildren. Keep only weak
    // identities so a write cannot pin an AccessKit node as a native child after it is unmounted.
    issued_children: Retained<AnyObject>,
    callback: Rc<RefCell<Option<ActionCallback>>>,
}

impl MacAccessibility {
    /// The view must be live, on the main thread, and not yet shown or focused.
    pub(super) unsafe fn new(view: *mut c_void, executor: ForegroundExecutor) -> Rc<Self> {
        let tree = RefCell::new(None);
        let callback = Rc::new(RefCell::new(None));
        let actions = Actions {
            callback: Rc::downgrade(&callback),
            executor: executor.clone(),
        };
        let adapter = unsafe { Adapter::new(view, false, actions) };
        let issued_children = unsafe {
            let raw: Id = msg_send![class!(NSHashTable), weakObjectsHashTable];
            Retained::retain(raw).expect("weakObjectsHashTable returned nil")
        };
        Rc::new(Self {
            adapter: RefCell::new(adapter),
            issued_children,
            tree,
            active: Cell::new(false),
            on_activate: Rc::new(RefCell::new(None)),
            executor,
            callback,
        })
    }

    pub(super) fn is_active(&self) -> bool {
        self.active.get()
    }

    pub(super) fn on_activate(&self, handler: ActivateCallback) {
        self.on_activate.replace(Some(handler));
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

const ACCESSIBILITY_IVAR: &CStr = c"gpuiAccessibility";

pub(super) unsafe fn register(decl: &mut ClassBuilder) {
    unsafe {
        decl.add_ivar::<*const c_void>(ACCESSIBILITY_IVAR);
        decl.add_method(
            sel!(accessibilityChildren),
            children as extern "C" fn(&'static AnyObject, Sel) -> Id,
        );
        decl.add_method(
            sel!(setAccessibilityChildren:),
            set_children as extern "C" fn(&'static AnyObject, Sel, Id),
        );
        decl.add_method(
            sel!(accessibilityFocusedUIElement),
            focus as extern "C" fn(&'static AnyObject, Sel) -> Id,
        );
        decl.add_method(
            sel!(accessibilityHitTest:),
            hit_test as extern "C" fn(&'static AnyObject, Sel, NSPoint) -> Id,
        );
    }
}

pub(super) unsafe fn attach(view: Id, bridge: Rc<MacAccessibility>) {
    unsafe {
        set_ivar(
            &*view,
            ACCESSIBILITY_IVAR,
            Rc::into_raw(bridge).cast::<c_void>(),
        )
    }
}

pub(super) unsafe fn detach(view: &mut AnyObject) {
    // NSView may ask for its children again during teardown.
    let pointer: *const c_void = unsafe {
        std::mem::replace(
            get_ivar_mut(view, ACCESSIBILITY_IVAR),
            std::ptr::null::<c_void>(),
        )
    };
    if !pointer.is_null() {
        unsafe { drop(Rc::from_raw(pointer.cast::<MacAccessibility>())) }
    }
}

fn bridge(view: &AnyObject) -> Option<&MacAccessibility> {
    // The view retains this reference until dealloc. AppKit invokes these methods and GPUI
    // destroys the view on the main thread. During NSView initialization the ivar is null.
    unsafe {
        (*get_ivar::<*const c_void>(view, ACCESSIBILITY_IVAR))
            .cast::<MacAccessibility>()
            .as_ref()
    }
}

extern "C" fn children(view: &AnyObject, _: Sel) -> Id {
    unsafe {
        let native: Id = msg_send![super(view, class!(NSView)), accessibilityChildren];
        let Some(bridge) = bridge(view) else {
            return native;
        };
        let semantic: Id = bridge
            .adapter
            .borrow_mut()
            .view_children(&mut InitialTree(bridge))
            .cast();
        let count: usize = msg_send![semantic, count];
        for index in 0..count {
            let item: Id = msg_send![semantic, objectAtIndex: index];
            let _: () = msg_send![&*bridge.issued_children, addObject: item];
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

extern "C" fn set_children(view: &AnyObject, _: Sel, children: Id) {
    unsafe {
        let Some(bridge) = bridge(view) else {
            let _: () = msg_send![super(view, class!(NSView)), setAccessibilityChildren: children];
            return;
        };
        if children.is_null() {
            let _: () = msg_send![super(view, class!(NSView)), setAccessibilityChildren: NIL];
            return;
        }
        let native: Id = msg_send![class!(NSMutableArray), array];
        let count: usize = msg_send![children, count];
        for index in 0..count {
            let item: Id = msg_send![children, objectAtIndex: index];
            let owned: Bool = msg_send![&*bridge.issued_children, containsObject: item];
            if !owned.as_bool() {
                let _: () = msg_send![native, addObject: item];
            }
        }
        let _: () = msg_send![super(view, class!(NSView)), setAccessibilityChildren: native];
    }
}

extern "C" fn focus(view: &AnyObject, _: Sel) -> Id {
    unsafe {
        if let Some(bridge) = bridge(view) {
            let focused: Id = bridge
                .adapter
                .borrow_mut()
                .focus(&mut InitialTree(bridge))
                .cast();
            if !focused.is_null() {
                return focused;
            }
        }
        msg_send![super(view, class!(NSView)), accessibilityFocusedUIElement]
    }
}

extern "C" fn hit_test(view: &AnyObject, _: Sel, point: NSPoint) -> Id {
    unsafe {
        let native: Id = msg_send![super(view, class!(NSView)), accessibilityHitTest: point];
        if !native.is_null() && !std::ptr::eq(native, view) {
            return native;
        }
        if let Some(bridge) = bridge(view) {
            return bridge
                .adapter
                .borrow_mut()
                .hit_test(
                    accesskit_macos::NSPoint::new(point.x, point.y),
                    &mut InitialTree(bridge),
                )
                .cast();
        }
        native
    }
}
