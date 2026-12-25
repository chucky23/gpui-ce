#[cfg(any(feature = "inspector", debug_assertions))]
use crate::Inspector;
use crate::{
    Action, AnyDrag, AnyElement, AnyImageCache, AnyTooltip, AnyView, App, AppContext, Arena, Asset,
    AsyncWindowContext, AvailableSpace, Background, BorderStyle, Bounds, BoxShadow, Capslock,
    Context, Corners, CursorHideMode, CursorStyle, Decorations, DeferredPriorityStack,
    DevicePixels, DispatchActionListener, DispatchNodeId, DispatchTree, DisplayId, Edges, Effect,
    Entity, EntityId, EventEmitter, FileDropEvent, FontId, FramePresentationSample, Global,
    GlobalElementId, GlyphId, GpuSpecs, Hsla, InputHandler, IsZero, KeyBinding, KeyContext,
    KeyDownEvent, KeyEvent, Keystroke, KeystrokeEvent, LayoutId, LineLayoutIndex, Modifiers,
    ModifiersChangedEvent, MonochromeSprite, MouseButton, MouseDownEvent, MouseEvent,
    MouseMoveEvent, MouseUpEvent, Path, Pixels, PlatformAtlas, PlatformDisplay, PlatformInput,
    PlatformInputHandler, PlatformWindow, Point, PolychromeSprite, Priority, PromptButton,
    PromptLevel, Quad, RasterCacheHandle, RasterCacheStats, RasterCompositorPresentationSample,
    RasterTileKey, RasterTileLookup, RasterTileRevision, Render, RenderGlyphParams, RenderImage,
    RenderImageParams, RenderSvgParams, Replay, ResizeEdge, SMOOTH_SVG_SCALE_FACTOR,
    SUBPIXEL_VARIANTS_X, SUBPIXEL_VARIANTS_Y, ScaledPixels, Scene, Shadow, SharedString, Size,
    StrikethroughStyle, Style, SubscriberSet, Subscription, SystemWindowTab,
    SystemWindowTabController, TabStopMap, TaffyLayoutEngine, Task, TextStyle, TextStyleRefinement,
    TransformationMatrix, Underline, UnderlineStyle, WindowAppearance, WindowBackgroundAppearance,
    WindowBounds, WindowControls, WindowDecorations, WindowOptions, WindowParams, WindowTextSystem,
    point, prelude::*, px, rems, size, transparent_black,
};
use anyhow::{Context as _, Result, anyhow};
use collections::{FxHashMap, FxHashSet};
use derive_more::{Deref, DerefMut};
use futures::FutureExt;
use futures::channel::oneshot;
use itertools::FoldWhile::{Continue, Done};
use itertools::Itertools;
#[cfg(target_os = "macos")]
use objc2_core_foundation::CFRetained;
#[cfg(target_os = "macos")]
use objc2_core_video::CVPixelBuffer;
use parking_lot::RwLock;
use raw_window_handle::{HandleError, HasDisplayHandle, HasWindowHandle};
use refineable::Refineable;
use slotmap::SlotMap;
use smallvec::SmallVec;
use std::{
    any::{Any, TypeId},
    borrow::Cow,
    cell::{Cell, RefCell},
    cmp,
    fmt::{Debug, Display},
    hash::{Hash, Hasher},
    marker::PhantomData,
    mem,
    ops::{DerefMut, Range},
    rc::Rc,
    sync::{
        Arc, Weak,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};
use util::post_inc;
use util::{ResultExt, measure};
use uuid::Uuid;

mod prompts;

use crate::util::atomic_incr_if_not_zero;
pub use prompts::*;

pub(crate) const DEFAULT_WINDOW_SIZE: Size<Pixels> = size(px(1536.), px(864.));

/// A 6:5 aspect ratio minimum window size to be used for functional,
/// additional-to-main-Zed windows, like the settings and rules library windows.
pub const DEFAULT_ADDITIONAL_WINDOW_SIZE: Size<Pixels> = Size {
    width: Pixels(900.),
    height: Pixels(750.),
};

/// Represents the two different phases when dispatching events.
#[derive(Default, Copy, Clone, Debug, Eq, PartialEq)]
pub enum DispatchPhase {
    /// After the capture phase comes the bubble phase, in which mouse event listeners are
    /// invoked front to back and keyboard event listeners are invoked from the focused element
    /// to the root of the element tree. This is the phase you'll most commonly want to use when
    /// registering event listeners.
    #[default]
    Bubble,
    /// During the initial capture phase, mouse event listeners are invoked back to front, and keyboard
    /// listeners are invoked from the root of the tree downward toward the focused element. This phase
    /// is used for special purposes such as clearing the "pressed" state for click events. If
    /// you stop event propagation during this phase, you need to know what you're doing. Handlers
    /// outside of the immediate region may rely on detecting non-local events during this phase.
    Capture,
}

impl DispatchPhase {
    /// Returns true if this represents the "bubble" phase.
    #[inline]
    pub fn bubble(self) -> bool {
        self == DispatchPhase::Bubble
    }

    /// Returns true if this represents the "capture" phase.
    #[inline]
    pub fn capture(self) -> bool {
        self == DispatchPhase::Capture
    }
}

struct WindowInvalidatorInner {
    pub dirty: bool,
    pub draw_phase: DrawPhase,
    pub dirty_views: FxHashSet<EntityId>,
}

#[derive(Clone)]
pub(crate) struct WindowInvalidator {
    inner: Rc<RefCell<WindowInvalidatorInner>>,
}

impl WindowInvalidator {
    pub fn new() -> Self {
        WindowInvalidator {
            inner: Rc::new(RefCell::new(WindowInvalidatorInner {
                dirty: true,
                draw_phase: DrawPhase::None,
                dirty_views: FxHashSet::default(),
            })),
        }
    }

    pub fn invalidate_view(&self, entity: EntityId, cx: &mut App) -> bool {
        let mut inner = self.inner.borrow_mut();
        #[cfg(feature = "frame-trace")]
        let frame_trace_invalidation_state = crate::frame_trace::is_detailed_enabled()
            .then_some((inner.dirty, inner.draw_phase != DrawPhase::None));
        inner.dirty_views.insert(entity);
        let invalidated = if inner.draw_phase == DrawPhase::None {
            inner.dirty = true;
            cx.push_effect(Effect::Notify { emitter: entity });
            true
        } else {
            false
        };
        #[cfg(feature = "frame-trace")]
        if let Some((was_dirty, was_drawing)) = frame_trace_invalidation_state {
            record_frame_trace_invalidation(1, was_dirty, was_drawing, 0);
        }
        invalidated
    }

    pub fn is_dirty(&self) -> bool {
        self.inner.borrow().dirty
    }

    pub fn set_dirty(&self, dirty: bool) {
        self.inner.borrow_mut().dirty = dirty
    }

    pub fn set_phase(&self, phase: DrawPhase) {
        self.inner.borrow_mut().draw_phase = phase
    }

    pub fn take_views(&self) -> FxHashSet<EntityId> {
        mem::take(&mut self.inner.borrow_mut().dirty_views)
    }

    pub fn replace_views(&self, views: FxHashSet<EntityId>) {
        self.inner.borrow_mut().dirty_views = views;
    }

    pub fn not_drawing(&self) -> bool {
        self.inner.borrow().draw_phase == DrawPhase::None
    }

    #[track_caller]
    pub fn debug_assert_paint(&self) {
        debug_assert!(
            matches!(self.inner.borrow().draw_phase, DrawPhase::Paint),
            "this method can only be called during paint"
        );
    }

    #[track_caller]
    pub fn debug_assert_prepaint(&self) {
        debug_assert!(
            matches!(self.inner.borrow().draw_phase, DrawPhase::Prepaint),
            "this method can only be called during request_layout, or prepaint"
        );
    }

    #[track_caller]
    pub fn debug_assert_paint_or_prepaint(&self) {
        debug_assert!(
            matches!(
                self.inner.borrow().draw_phase,
                DrawPhase::Paint | DrawPhase::Prepaint
            ),
            "this method can only be called during request_layout, prepaint, or paint"
        );
    }
}

#[cfg(feature = "frame-trace")]
fn record_frame_trace_invalidation(
    source: u64,
    was_dirty: bool,
    was_drawing: bool,
    logical_frame_id: u64,
) {
    if !crate::frame_trace::is_detailed_enabled() {
        return;
    }
    let mut event = crate::frame_trace::FrameTraceEvent::now(
        crate::frame_trace::FrameTraceEventKind::WindowInvalidated,
    );
    event.request_reason = source;
    event.logical_frame_id = logical_frame_id;
    event.input_sequence_id = crate::frame_trace::current_appkit_input_sequence_id();
    if was_dirty {
        event.flags |= crate::frame_trace::FLAG_INVALIDATION_ALREADY_DIRTY;
    }
    if was_drawing {
        event.flags |= crate::frame_trace::FLAG_INVALIDATION_DURING_DRAW;
    }
    crate::frame_trace::record(event);
}

type AnyObserver = Box<dyn FnMut(&mut Window, &mut App) -> bool + 'static>;

pub(crate) type AnyWindowFocusListener =
    Box<dyn FnMut(&WindowFocusEvent, &mut Window, &mut App) -> bool + 'static>;

pub(crate) struct WindowFocusEvent {
    pub(crate) previous_focus_path: SmallVec<[FocusId; 8]>,
    pub(crate) current_focus_path: SmallVec<[FocusId; 8]>,
}

impl WindowFocusEvent {
    pub fn is_focus_in(&self, focus_id: FocusId) -> bool {
        !self.previous_focus_path.contains(&focus_id) && self.current_focus_path.contains(&focus_id)
    }

    pub fn is_focus_out(&self, focus_id: FocusId) -> bool {
        self.previous_focus_path.contains(&focus_id) && !self.current_focus_path.contains(&focus_id)
    }
}

/// This is provided when subscribing for `Context::on_focus_out` events.
pub struct FocusOutEvent {
    /// A weak focus handle representing what was blurred.
    pub blurred: WeakFocusHandle,
}

slotmap::new_key_type! {
    /// A globally unique identifier for a focusable element.
    pub struct FocusId;
}

thread_local! {
    pub(crate) static ELEMENT_ARENA: RefCell<Arena> = RefCell::new(Arena::new(1024 * 1024));
}

struct ElementArenaScopeGuard;

impl ElementArenaScopeGuard {
    fn enter() -> Self {
        ELEMENT_ARENA.with_borrow_mut(Arena::begin_scope);
        Self
    }
}

impl Drop for ElementArenaScopeGuard {
    fn drop(&mut self) {
        ELEMENT_ARENA.with_borrow_mut(Arena::end_scope);
    }
}

/// Returned when the element arena has been used and so must be cleared before the next draw.
#[must_use]
pub struct ArenaClearNeeded;

impl ArenaClearNeeded {
    /// Clear the element arena.
    pub fn clear(self) {
        ELEMENT_ARENA.with_borrow_mut(|element_arena| {
            element_arena.clear();
        });
    }
}

pub(crate) type FocusMap = RwLock<SlotMap<FocusId, FocusRef>>;
pub(crate) struct FocusRef {
    pub(crate) ref_count: AtomicUsize,
    pub(crate) tab_index: isize,
    pub(crate) tab_stop: bool,
}

impl FocusId {
    /// Obtains whether the element associated with this handle is currently focused.
    pub fn is_focused(&self, window: &Window) -> bool {
        window.focus == Some(*self)
    }

    /// Obtains whether the element associated with this handle contains the focused
    /// element or is itself focused.
    pub fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        window
            .focused(cx)
            .is_some_and(|focused| self.contains(focused.id, window))
    }

    /// Obtains whether the element associated with this handle is contained within the
    /// focused element or is itself focused.
    pub fn within_focused(&self, window: &Window, cx: &App) -> bool {
        let focused = window.focused(cx);
        focused.is_some_and(|focused| focused.id.contains(*self, window))
    }

    /// Obtains whether this handle contains the given handle in the most recently rendered frame.
    pub(crate) fn contains(&self, other: Self, window: &Window) -> bool {
        window
            .rendered_frame
            .dispatch_tree
            .focus_contains(*self, other)
    }
}

/// A handle which can be used to track and manipulate the focused element in a window.
pub struct FocusHandle {
    pub(crate) id: FocusId,
    handles: Arc<FocusMap>,
    /// The index of this element in the tab order.
    pub tab_index: isize,
    /// Whether this element can be focused by tab navigation.
    pub tab_stop: bool,
}

impl std::fmt::Debug for FocusHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_fmt(format_args!("FocusHandle({:?})", self.id))
    }
}

impl FocusHandle {
    pub(crate) fn new(handles: &Arc<FocusMap>) -> Self {
        let id = handles.write().insert(FocusRef {
            ref_count: AtomicUsize::new(1),
            tab_index: 0,
            tab_stop: false,
        });

        Self {
            id,
            tab_index: 0,
            tab_stop: false,
            handles: handles.clone(),
        }
    }

    pub(crate) fn for_id(id: FocusId, handles: &Arc<FocusMap>) -> Option<Self> {
        let lock = handles.read();
        let focus = lock.get(id)?;
        if atomic_incr_if_not_zero(&focus.ref_count) == 0 {
            return None;
        }
        Some(Self {
            id,
            tab_index: focus.tab_index,
            tab_stop: focus.tab_stop,
            handles: handles.clone(),
        })
    }

    /// Sets the tab index of the element associated with this handle.
    pub fn tab_index(mut self, index: isize) -> Self {
        self.tab_index = index;
        if let Some(focus) = self.handles.write().get_mut(self.id) {
            focus.tab_index = index;
        }
        self
    }

    /// Sets whether the element associated with this handle is a tab stop.
    ///
    /// When `false`, the element will not be included in the tab order.
    pub fn tab_stop(mut self, tab_stop: bool) -> Self {
        self.tab_stop = tab_stop;
        if let Some(focus) = self.handles.write().get_mut(self.id) {
            focus.tab_stop = tab_stop;
        }
        self
    }

    /// Converts this focus handle into a weak variant, which does not prevent it from being released.
    pub fn downgrade(&self) -> WeakFocusHandle {
        WeakFocusHandle {
            id: self.id,
            handles: Arc::downgrade(&self.handles),
        }
    }

    /// Moves the focus to the element associated with this handle.
    pub fn focus(&self, window: &mut Window) {
        window.focus(self)
    }

    /// Obtains whether the element associated with this handle is currently focused.
    pub fn is_focused(&self, window: &Window) -> bool {
        self.id.is_focused(window)
    }

    /// Obtains whether the element associated with this handle contains the focused
    /// element or is itself focused.
    pub fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        self.id.contains_focused(window, cx)
    }

    /// Obtains whether the element associated with this handle is contained within the
    /// focused element or is itself focused.
    pub fn within_focused(&self, window: &Window, cx: &mut App) -> bool {
        self.id.within_focused(window, cx)
    }

    /// Obtains whether this handle contains the given handle in the most recently rendered frame.
    pub fn contains(&self, other: &Self, window: &Window) -> bool {
        self.id.contains(other.id, window)
    }

    /// Dispatch an action on the element that rendered this focus handle
    pub fn dispatch_action(&self, action: &dyn Action, window: &mut Window, cx: &mut App) {
        if let Some(node_id) = window
            .rendered_frame
            .dispatch_tree
            .focusable_node_id(self.id)
        {
            window.dispatch_action_on_node(node_id, action, cx)
        }
    }
}

impl Clone for FocusHandle {
    fn clone(&self) -> Self {
        Self::for_id(self.id, &self.handles).unwrap()
    }
}

impl PartialEq for FocusHandle {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for FocusHandle {}

impl Drop for FocusHandle {
    fn drop(&mut self) {
        self.handles
            .read()
            .get(self.id)
            .unwrap()
            .ref_count
            .fetch_sub(1, SeqCst);
    }
}

/// A weak reference to a focus handle.
#[derive(Clone, Debug)]
pub struct WeakFocusHandle {
    pub(crate) id: FocusId,
    pub(crate) handles: Weak<FocusMap>,
}

impl WeakFocusHandle {
    /// Attempts to upgrade the [WeakFocusHandle] to a [FocusHandle].
    pub fn upgrade(&self) -> Option<FocusHandle> {
        let handles = self.handles.upgrade()?;
        FocusHandle::for_id(self.id, &handles)
    }
}

impl PartialEq for WeakFocusHandle {
    fn eq(&self, other: &WeakFocusHandle) -> bool {
        self.id == other.id
    }
}

impl Eq for WeakFocusHandle {}

impl PartialEq<FocusHandle> for WeakFocusHandle {
    fn eq(&self, other: &FocusHandle) -> bool {
        self.id == other.id
    }
}

impl PartialEq<WeakFocusHandle> for FocusHandle {
    fn eq(&self, other: &WeakFocusHandle) -> bool {
        self.id == other.id
    }
}

/// Focusable allows users of your view to easily
/// focus it (using window.focus_view(cx, view))
pub trait Focusable: 'static {
    /// Returns the focus handle associated with this view.
    fn focus_handle(&self, cx: &App) -> FocusHandle;
}

impl<V: Focusable> Focusable for Entity<V> {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.read(cx).focus_handle(cx)
    }
}

/// ManagedView is a view (like a Modal, Popover, Menu, etc.)
/// where the lifecycle of the view is handled by another view.
pub trait ManagedView: Focusable + EventEmitter<DismissEvent> + Render {}

impl<M: Focusable + EventEmitter<DismissEvent> + Render> ManagedView for M {}

/// Emitted by implementers of [`ManagedView`] to indicate the view should be dismissed, such as when a view is presented as a modal.
pub struct DismissEvent;

type FrameCallback = Box<dyn FnOnce(&mut Window, &mut App)>;
type PresentedFrameCallback = Box<dyn FnOnce(FramePresentationSample, &mut Window, &mut App)>;

pub(crate) type AnyMouseListener =
    Box<dyn FnMut(&dyn Any, DispatchPhase, &mut Window, &mut App) + 'static>;

#[derive(Clone)]
pub(crate) struct CursorStyleRequest {
    pub(crate) hitbox_id: Option<HitboxId>,
    pub(crate) style: CursorStyle,
}

/// The result of a hit test at a given window position.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HitTest {
    /// Hitbox IDs containing the tested point, ordered from frontmost (highest z-order)
    /// to backmost, stopping at the first [`HitboxBehavior::BlockMouse`] hitbox.
    pub ids: SmallVec<[HitboxId; 8]>,
    /// Number of leading entries in `ids` that receive hover and pointer events
    /// (stopping at the first [`HitboxBehavior::BlockMouseExceptScroll`] hitbox).
    pub hover_hitbox_count: usize,
}

impl HitTest {
    /// Returns the frontmost slice of hitboxes that receive hover and pointer events.
    pub fn hover_ids(&self) -> &[HitboxId] {
        &self.ids[..self.hover_hitbox_count.min(self.ids.len())]
    }

    /// Returns whether `hitbox_id` is in the hoverable (non-occluded) prefix of this hit test.
    pub fn is_hovered(&self, hitbox_id: HitboxId) -> bool {
        self.hover_ids().contains(&hitbox_id)
    }

    /// Returns whether `hitbox_id` is present anywhere in this hit test (including scroll-through).
    pub fn contains(&self, hitbox_id: HitboxId) -> bool {
        self.ids.contains(&hitbox_id)
    }

    /// Returns the frontmost hitbox ID at the tested position, if any.
    pub fn top_hitbox(&self) -> Option<HitboxId> {
        self.ids.first().copied()
    }
}

/// A type of window control area that corresponds to the platform window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowControlArea {
    /// An area that allows dragging of the platform window.
    Drag,
    /// An area that allows closing of the platform window.
    Close,
    /// An area that allows maximizing of the platform window.
    Max,
    /// An area that allows minimizing of the platform window.
    Min,
}

/// An identifier for a [Hitbox] which also includes [HitboxBehavior].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct HitboxId(u64);

impl HitboxId {
    /// Checks if the hitbox with this ID is currently hovered. Except when handling
    /// `ScrollWheelEvent`, this is typically what you want when determining whether to handle mouse
    /// events or paint hover styles.
    ///
    /// Returns `false` when the last input modality was keyboard so keyboard navigation
    /// suppresses hover highlights, unless this hitbox currently captures the pointer.
    ///
    /// See [`Hitbox::is_hovered`] for details.
    pub fn is_hovered(self, window: &Window) -> bool {
        if window.captured_hitbox == Some(self) {
            return true;
        }
        if window.last_input_was_keyboard() {
            return false;
        }
        self.hit_test(window)
    }

    pub(crate) fn is_hovered_ignoring_last_input(self, window: &Window) -> bool {
        if window.captured_hitbox == Some(self) {
            return true;
        }
        self.hit_test(window)
    }

    fn hit_test(self, window: &Window) -> bool {
        let hit_test = &window.mouse_hit_test;
        for id in hit_test.ids.iter().take(hit_test.hover_hitbox_count) {
            if self == *id {
                return true;
            }
        }
        false
    }

    /// Checks if the hitbox with this ID contains the mouse and should handle scroll events.
    /// Typically this should only be used when handling `ScrollWheelEvent`, and otherwise
    /// `is_hovered` should be used. See the documentation of `Hitbox::is_hovered` for details about
    /// this distinction.
    pub fn should_handle_scroll(self, window: &Window) -> bool {
        window.mouse_hit_test.ids.contains(&self)
    }

    fn next(mut self) -> HitboxId {
        HitboxId(self.0.wrapping_add(1))
    }
}

/// A rectangular region that potentially blocks hitboxes inserted prior.
/// See [Window::insert_hitbox] for more details.
#[derive(Clone, Debug, Deref)]
pub struct Hitbox {
    /// A unique identifier for the hitbox.
    pub id: HitboxId,
    /// The bounds of the hitbox.
    #[deref]
    pub bounds: Bounds<Pixels>,
    /// The content mask when the hitbox was inserted.
    pub content_mask: ContentMask<Pixels>,
    /// Flags that specify hitbox behavior.
    pub behavior: HitboxBehavior,
}

impl Hitbox {
    /// Checks if the hitbox is currently hovered. Except when handling `ScrollWheelEvent`, this is
    /// typically what you want when determining whether to handle mouse events or paint hover
    /// styles.
    ///
    /// This can return `false` even when the hitbox contains the mouse, if a hitbox in front of
    /// this sets `HitboxBehavior::BlockMouse` (`InteractiveElement::occlude`) or
    /// `HitboxBehavior::BlockMouseExceptScroll` (`InteractiveElement::block_mouse_except_scroll`).
    ///
    /// Handling of `ScrollWheelEvent` should typically use `should_handle_scroll` instead.
    /// Concretely, this is due to use-cases like overlays that cause the elements under to be
    /// non-interactive while still allowing scrolling. More abstractly, this is because
    /// `is_hovered` is about element interactions directly under the mouse - mouse moves, clicks,
    /// hover styling, etc. In contrast, scrolling is about finding the current outer scrollable
    /// container.
    pub fn is_hovered(&self, window: &Window) -> bool {
        self.id.is_hovered(window)
    }

    /// Checks if the hitbox contains the mouse and should handle scroll events. Typically this
    /// should only be used when handling `ScrollWheelEvent`, and otherwise `is_hovered` should be
    /// used. See the documentation of `Hitbox::is_hovered` for details about this distinction.
    ///
    /// This can return `false` even when the hitbox contains the mouse, if a hitbox in front of
    /// this sets `HitboxBehavior::BlockMouse` (`InteractiveElement::occlude`).
    pub fn should_handle_scroll(&self, window: &Window) -> bool {
        self.id.should_handle_scroll(window)
    }
}

/// How the hitbox affects mouse behavior.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum HitboxBehavior {
    /// Normal hitbox mouse behavior, doesn't affect mouse handling for other hitboxes.
    #[default]
    Normal,

    /// All hitboxes behind this hitbox will be ignored and so will have `hitbox.is_hovered() ==
    /// false` and `hitbox.should_handle_scroll() == false`. Typically for elements this causes
    /// skipping of all mouse events, hover styles, and tooltips. This flag is set by
    /// [`InteractiveElement::occlude`].
    ///
    /// For mouse handlers that check those hitboxes, this behaves the same as registering a
    /// bubble-phase handler for every mouse event type:
    ///
    /// ```ignore
    /// window.on_mouse_event(move |_: &EveryMouseEventTypeHere, phase, window, cx| {
    ///     if phase == DispatchPhase::Capture && hitbox.is_hovered(window) {
    ///         cx.stop_propagation();
    ///     }
    /// })
    /// ```
    ///
    /// This has effects beyond event handling - any use of hitbox checking, such as hover
    /// styles and tooltips. These other behaviors are the main point of this mechanism. An
    /// alternative might be to not affect mouse event handling - but this would allow
    /// inconsistent UI where clicks and moves interact with elements that are not considered to
    /// be hovered.
    BlockMouse,

    /// All hitboxes behind this hitbox will have `hitbox.is_hovered() == false`, even when
    /// `hitbox.should_handle_scroll() == true`. Typically for elements this causes all mouse
    /// interaction except scroll events to be ignored - see the documentation of
    /// [`Hitbox::is_hovered`] for details. This flag is set by
    /// [`InteractiveElement::block_mouse_except_scroll`].
    ///
    /// For mouse handlers that check those hitboxes, this behaves the same as registering a
    /// bubble-phase handler for every mouse event type **except** `ScrollWheelEvent`:
    ///
    /// ```ignore
    /// window.on_mouse_event(move |_: &EveryMouseEventTypeExceptScroll, phase, window, cx| {
    ///     if phase == DispatchPhase::Bubble && hitbox.should_handle_scroll(window) {
    ///         cx.stop_propagation();
    ///     }
    /// })
    /// ```
    ///
    /// See the documentation of [`Hitbox::is_hovered`] for details of why `ScrollWheelEvent` is
    /// handled differently than other mouse events. If also blocking these scroll events is
    /// desired, then a `cx.stop_propagation()` handler like the one above can be used.
    ///
    /// This has effects beyond event handling - this affects any use of `is_hovered`, such as
    /// hover styles and tooltips. These other behaviors are the main point of this mechanism.
    /// An alternative might be to not affect mouse event handling - but this would allow
    /// inconsistent UI where clicks and moves interact with elements that are not considered to
    /// be hovered.
    BlockMouseExceptScroll,
}

/// An identifier for a tooltip.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TooltipId(usize);

impl TooltipId {
    /// Checks if the tooltip is currently hovered.
    pub fn is_hovered(&self, window: &Window) -> bool {
        window
            .tooltip_bounds
            .as_ref()
            .is_some_and(|tooltip_bounds| {
                tooltip_bounds.id == *self
                    && tooltip_bounds.bounds.contains(&window.mouse_position())
            })
    }
}

pub(crate) struct TooltipBounds {
    id: TooltipId,
    bounds: Bounds<Pixels>,
}

#[derive(Clone)]
pub(crate) struct TooltipRequest {
    id: TooltipId,
    tooltip: AnyTooltip,
}

pub(crate) struct DeferredDraw {
    current_view: EntityId,
    priority: usize,
    parent_node: DispatchNodeId,
    element_id_stack: SmallVec<[ElementId; 32]>,
    text_style_stack: Vec<TextStyleRefinement>,
    element: Option<AnyElement>,
    absolute_offset: Point<Pixels>,
    content_mask: Option<ContentMask<Pixels>>,
    prepaint_range: Range<PrepaintStateIndex>,
    paint_range: Range<PaintIndex>,
}

pub(crate) struct Frame {
    pub(crate) semantic_paint: Vec<crate::accessibility::SemanticPaint>,
    pub(crate) focus: Option<FocusId>,
    pub(crate) window_active: bool,
    pub(crate) element_states: FxHashMap<(GlobalElementId, TypeId), ElementStateBox>,
    accessed_element_states: Vec<(GlobalElementId, TypeId)>,
    pub(crate) mouse_listeners: Vec<Option<AnyMouseListener>>,
    pub(crate) dispatch_tree: DispatchTree,
    pub(crate) scene: Scene,
    pub(crate) hitboxes: Vec<Hitbox>,
    pub(crate) window_control_hitboxes: Vec<(WindowControlArea, Hitbox)>,
    pub(crate) deferred_draws: Vec<DeferredDraw>,
    pub(crate) input_handlers: Vec<Option<PlatformInputHandler>>,
    pub(crate) tooltip_requests: Vec<Option<TooltipRequest>>,
    pub(crate) cursor_styles: Vec<CursorStyleRequest>,
    #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
    pub(crate) debug_bounds: FxHashMap<String, Bounds<Pixels>>,
    #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
    debug_bounds_log: Vec<(String, Bounds<Pixels>)>,
    #[cfg(feature = "testing-hooks")]
    pub(crate) testing_debug_bounds: FxHashMap<String, TestingDebugBounds>,
    #[cfg(feature = "testing-hooks")]
    testing_debug_bounds_log: Vec<(String, TestingDebugBounds)>,
    #[cfg(feature = "testing-hooks")]
    pub(crate) testing_hitbox_ids: FxHashMap<HitboxId, String>,
    #[cfg(feature = "testing-hooks")]
    testing_hitbox_ids_log: Vec<(HitboxId, String)>,
    #[cfg(feature = "testing-hooks")]
    pub(crate) testing_node_hitboxes: FxHashMap<String, HitboxId>,
    #[cfg(feature = "testing-hooks")]
    testing_node_hitboxes_log: Vec<(String, HitboxId)>,
    #[cfg(feature = "testing-hooks")]
    pub(crate) testing_focus_ids: FxHashMap<FocusId, String>,
    #[cfg(feature = "testing-hooks")]
    testing_focus_ids_log: Vec<(FocusId, String)>,
    #[cfg(feature = "testing-hooks")]
    pub(crate) testing_active_animations: Vec<(String, bool)>,
    #[cfg(any(feature = "inspector", debug_assertions))]
    pub(crate) next_inspector_instance_ids: FxHashMap<Rc<crate::InspectorElementPath>, usize>,
    #[cfg(any(feature = "inspector", debug_assertions))]
    pub(crate) inspector_hitboxes: FxHashMap<HitboxId, crate::InspectorElementId>,
    pub(crate) tab_stops: TabStopMap,
}

#[cfg(feature = "testing-hooks")]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TestingDebugBounds {
    pub bounds: Bounds<Pixels>,
    pub raw_bounds: Bounds<Pixels>,
    pub visible: bool,
    pub clipped: bool,
}

#[cfg(feature = "testing-hooks")]
pub(crate) fn testing_is_bounds_clipped(visible: Bounds<Pixels>, raw: Bounds<Pixels>) -> bool {
    const EPSILON: f32 = 1e-3;
    if raw.is_empty() {
        return false;
    }
    if visible.is_empty() {
        return true;
    }
    (visible.left().0 - raw.left().0).abs() > EPSILON
        || (visible.top().0 - raw.top().0).abs() > EPSILON
        || (visible.right().0 - raw.right().0).abs() > EPSILON
        || (visible.bottom().0 - raw.bottom().0).abs() > EPSILON
}

#[cfg(feature = "testing-hooks")]
pub(crate) fn testing_compute_node_bounds(
    content_mask: &ContentMask<Pixels>,
    bounds: Bounds<Pixels>,
    transform: TransformationMatrix,
    scale_factor: f32,
) -> (Bounds<Pixels>, Bounds<Pixels>, bool) {
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let visible_scaled = content_mask.visible_bounds(bounds, transform, scale);
    let to_logical = |scaled: Bounds<ScaledPixels>| -> Bounds<Pixels> {
        if scaled.is_empty() {
            Bounds::default()
        } else {
            Bounds::new(
                point(px(scaled.origin.x.0 / scale), px(scaled.origin.y.0 / scale)),
                size(
                    px(scaled.size.width.0 / scale),
                    px(scaled.size.height.0 / scale),
                ),
            )
        }
    };
    let raw = if transform == TransformationMatrix::unit() {
        bounds
    } else {
        to_logical(transform.bounding_box(&bounds.scale(scale)))
    };
    let visible = to_logical(visible_scaled);
    let clipped = testing_is_bounds_clipped(visible, raw);
    (visible, raw, clipped)
}

#[derive(Clone, Default)]
pub(crate) struct PrepaintStateIndex {
    hitboxes_index: usize,
    tooltips_index: usize,
    deferred_draws_index: usize,
    dispatch_tree_index: usize,
    accessed_element_states_index: usize,
    line_layout_index: LineLayoutIndex,
}

#[derive(Clone, Default)]
pub(crate) struct PaintIndex {
    scene_index: usize,
    mouse_listeners_index: usize,
    input_handlers_index: usize,
    cursor_styles_index: usize,
    accessed_element_states_index: usize,
    tab_handle_index: usize,
    semantic_index: usize,
    line_layout_index: LineLayoutIndex,
    #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
    debug_bounds_index: usize,
    #[cfg(feature = "testing-hooks")]
    testing_debug_bounds_index: usize,
    #[cfg(feature = "testing-hooks")]
    testing_hitbox_ids_index: usize,
    #[cfg(feature = "testing-hooks")]
    testing_node_hitboxes_index: usize,
    #[cfg(feature = "testing-hooks")]
    testing_focus_ids_index: usize,
    #[cfg(feature = "testing-hooks")]
    testing_active_animations_index: usize,
}

impl Frame {
    pub(crate) fn new(dispatch_tree: DispatchTree) -> Self {
        Frame {
            semantic_paint: Vec::new(),
            focus: None,
            window_active: false,
            element_states: FxHashMap::default(),
            accessed_element_states: Vec::new(),
            mouse_listeners: Vec::new(),
            dispatch_tree,
            scene: Scene::default(),
            hitboxes: Vec::new(),
            window_control_hitboxes: Vec::new(),
            deferred_draws: Vec::new(),
            input_handlers: Vec::new(),
            tooltip_requests: Vec::new(),
            cursor_styles: Vec::new(),

            #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
            debug_bounds: FxHashMap::default(),
            #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
            debug_bounds_log: Vec::new(),
            #[cfg(feature = "testing-hooks")]
            testing_debug_bounds: FxHashMap::default(),
            #[cfg(feature = "testing-hooks")]
            testing_debug_bounds_log: Vec::new(),
            #[cfg(feature = "testing-hooks")]
            testing_hitbox_ids: FxHashMap::default(),
            #[cfg(feature = "testing-hooks")]
            testing_hitbox_ids_log: Vec::new(),
            #[cfg(feature = "testing-hooks")]
            testing_node_hitboxes: FxHashMap::default(),
            #[cfg(feature = "testing-hooks")]
            testing_node_hitboxes_log: Vec::new(),
            #[cfg(feature = "testing-hooks")]
            testing_focus_ids: FxHashMap::default(),
            #[cfg(feature = "testing-hooks")]
            testing_focus_ids_log: Vec::new(),
            #[cfg(feature = "testing-hooks")]
            testing_active_animations: Vec::new(),

            #[cfg(any(feature = "inspector", debug_assertions))]
            next_inspector_instance_ids: FxHashMap::default(),

            #[cfg(any(feature = "inspector", debug_assertions))]
            inspector_hitboxes: FxHashMap::default(),
            tab_stops: TabStopMap::default(),
        }
    }

    pub(crate) fn clear(&mut self) {
        self.element_states.clear();
        self.accessed_element_states.clear();
        self.mouse_listeners.clear();
        self.dispatch_tree.clear();
        self.scene.clear();
        self.input_handlers.clear();
        self.tooltip_requests.clear();
        self.cursor_styles.clear();
        self.semantic_paint.clear();
        self.hitboxes.clear();
        self.window_control_hitboxes.clear();
        self.deferred_draws.clear();
        self.tab_stops.clear();
        self.focus = None;

        #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
        {
            self.debug_bounds.clear();
            self.debug_bounds_log.clear();
        }
        #[cfg(feature = "testing-hooks")]
        {
            self.testing_debug_bounds.clear();
            self.testing_debug_bounds_log.clear();
            self.testing_hitbox_ids.clear();
            self.testing_hitbox_ids_log.clear();
            self.testing_node_hitboxes.clear();
            self.testing_node_hitboxes_log.clear();
            self.testing_focus_ids.clear();
            self.testing_focus_ids_log.clear();
            self.testing_active_animations.clear();
        }

        #[cfg(any(feature = "inspector", debug_assertions))]
        {
            self.next_inspector_instance_ids.clear();
            self.inspector_hitboxes.clear();
        }
    }

    #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
    pub(crate) fn record_debug_bounds(&mut self, selector: String, bounds: Bounds<Pixels>) {
        self.debug_bounds_log.push((selector.clone(), bounds));
        self.debug_bounds.insert(selector, bounds);
    }

    #[cfg(feature = "testing-hooks")]
    pub(crate) fn record_testing_debug_bounds(
        &mut self,
        selector: String,
        entry: TestingDebugBounds,
    ) {
        self.testing_debug_bounds_log
            .push((selector.clone(), entry));
        self.testing_debug_bounds.insert(selector, entry);
    }

    #[cfg(feature = "testing-hooks")]
    pub(crate) fn record_testing_hitbox(&mut self, hitbox_id: HitboxId, stable_id: String) {
        self.testing_hitbox_ids_log
            .push((hitbox_id, stable_id.clone()));
        self.testing_hitbox_ids.insert(hitbox_id, stable_id.clone());
        self.testing_node_hitboxes_log
            .push((stable_id.clone(), hitbox_id));
        self.testing_node_hitboxes.insert(stable_id, hitbox_id);
    }

    #[cfg(feature = "testing-hooks")]
    pub(crate) fn record_testing_focus_id(&mut self, focus_id: FocusId, stable_id: String) {
        self.testing_focus_ids_log
            .push((focus_id, stable_id.clone()));
        self.testing_focus_ids.insert(focus_id, stable_id);
    }

    pub(crate) fn cursor_style(&self, window: &Window) -> Option<CursorStyle> {
        self.cursor_styles
            .iter()
            .rev()
            .fold_while(None, |style, request| match request.hitbox_id {
                None => Done(Some(request.style)),
                Some(hitbox_id) => Continue(style.or_else(|| {
                    hitbox_id
                        .is_hovered_ignoring_last_input(window)
                        .then_some(request.style)
                })),
            })
            .into_inner()
    }

    pub(crate) fn hit_test(&self, position: Point<Pixels>) -> HitTest {
        let mut set_hover_hitbox_count = false;
        let mut hit_test = HitTest::default();
        for hitbox in self.hitboxes.iter().rev() {
            let bounds = hitbox.bounds.intersect(&hitbox.content_mask.bounds);
            if bounds.contains(&position) {
                hit_test.ids.push(hitbox.id);
                if !set_hover_hitbox_count
                    && hitbox.behavior == HitboxBehavior::BlockMouseExceptScroll
                {
                    hit_test.hover_hitbox_count = hit_test.ids.len();
                    set_hover_hitbox_count = true;
                }
                if hitbox.behavior == HitboxBehavior::BlockMouse {
                    break;
                }
            }
        }
        if !set_hover_hitbox_count {
            hit_test.hover_hitbox_count = hit_test.ids.len();
        }
        hit_test
    }

    pub(crate) fn focus_path(&self) -> SmallVec<[FocusId; 8]> {
        self.focus
            .map(|focus_id| self.dispatch_tree.focus_path(focus_id))
            .unwrap_or_default()
    }

    pub(crate) fn finish(&mut self, prev_frame: &mut Self) {
        for element_state_key in &self.accessed_element_states {
            if let Some((element_state_key, element_state)) =
                prev_frame.element_states.remove_entry(element_state_key)
            {
                self.element_states.insert(element_state_key, element_state);
            }
        }

        self.scene.finish();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Ord, PartialOrd)]
enum InputModality {
    Mouse,
    Keyboard,
}

/// Dominant axis locked for an in-progress scroll gesture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollAxis {
    /// Horizontal scrolling dominates the gesture.
    Horizontal,
    /// Vertical scrolling dominates the gesture.
    Vertical,
}

#[derive(Debug, Default)]
struct OngoingScroll {
    locked_axis: Option<ScrollAxis>,
    last_event_at: Option<Instant>,
    ended_at: Option<Instant>,
}

impl OngoingScroll {
    const MOMENTUM_GRACE: Duration = Duration::from_millis(150);
    const DISCRETE_GESTURE_GAP: Duration = Duration::from_millis(250);

    fn resolve_axis(
        &mut self,
        touch_phase: crate::TouchPhase,
        delta: Point<Pixels>,
        now: Instant,
    ) -> Option<ScrollAxis> {
        let abs_x = f32::from(delta.x).abs();
        let abs_y = f32::from(delta.y).abs();

        match touch_phase {
            crate::TouchPhase::Started => {
                self.locked_axis = None;
                self.ended_at = None;
            }
            crate::TouchPhase::Moved => {
                if let Some(ended_at) = self.ended_at
                    && now.saturating_duration_since(ended_at) > Self::MOMENTUM_GRACE
                {
                    self.locked_axis = None;
                    self.ended_at = None;
                } else if let Some(last_at) = self.last_event_at
                    && now.saturating_duration_since(last_at) > Self::DISCRETE_GESTURE_GAP
                {
                    self.locked_axis = None;
                    self.ended_at = None;
                }
            }
            crate::TouchPhase::Ended => {}
        }

        self.last_event_at = Some(now);

        let axis = match self.locked_axis {
            Some(locked) => Some(locked),
            None if abs_x > f32::EPSILON || abs_y > f32::EPSILON => {
                let chosen = if abs_x > abs_y {
                    ScrollAxis::Horizontal
                } else {
                    ScrollAxis::Vertical
                };
                self.locked_axis = Some(chosen);
                Some(chosen)
            }
            None => None,
        };

        if touch_phase == crate::TouchPhase::Ended {
            if self.ended_at.is_some() {
                // Второе `Ended` соответствует окончанию инерции (`momentumPhase`),
                // поэтому блокировку оси можно снять сразу.
                self.locked_axis = None;
                self.ended_at = None;
            } else {
                // Первое `Ended` (отрыв пальцев) сохраняет ось на короткое окно,
                // чтобы последующая инерция macOS не срывалась на другую ось.
                self.ended_at = Some(now);
            }
        }

        axis
    }
}

/// Holds the state for a specific window.
pub struct Window {
    accessibility: crate::accessibility::AccessibilityTree,
    pub(crate) handle: AnyWindowHandle,
    pub(crate) invalidator: WindowInvalidator,
    pub(crate) removed: bool,
    pub(crate) platform_window: Box<dyn PlatformWindow>,
    display_id: Option<DisplayId>,
    sprite_atlas: Arc<dyn PlatformAtlas>,
    text_system: Arc<WindowTextSystem>,
    rem_size: Pixels,
    /// The stack of override values for the window's rem size.
    ///
    /// This is used by `with_rem_size` to allow rendering an element tree with
    /// a given rem size.
    rem_size_override_stack: SmallVec<[Pixels; 8]>,
    pub(crate) viewport_size: Size<Pixels>,
    layout_engine: Option<TaffyLayoutEngine>,
    pub(crate) root: Option<AnyView>,
    pub(crate) element_id_stack: SmallVec<[ElementId; 32]>,
    pub(crate) text_style_stack: Vec<TextStyleRefinement>,
    pub(crate) rendered_entity_stack: Vec<EntityId>,
    pub(crate) element_offset_stack: Vec<Point<Pixels>>,
    pub(crate) element_opacity: f32,
    pub(crate) element_transform: TransformationMatrix,
    pub(crate) content_mask_stack: Vec<ContentMask<Pixels>>,
    pub(crate) requested_autoscroll: Option<Bounds<Pixels>>,
    pub(crate) image_cache_stack: Vec<AnyImageCache>,
    pub(crate) rendered_frame: Frame,
    pub(crate) next_frame: Frame,
    next_hitbox_id: HitboxId,
    pub(crate) next_tooltip_id: TooltipId,
    pub(crate) tooltip_bounds: Option<TooltipBounds>,
    next_frame_callbacks: Rc<RefCell<Vec<FrameCallback>>>,
    presented_frame_callbacks: Vec<PresentedFrameCallback>,
    pub(crate) dirty_views: FxHashSet<EntityId>,
    focus_listeners: SubscriberSet<(), AnyWindowFocusListener>,
    pub(crate) focus_lost_listeners: SubscriberSet<(), AnyObserver>,
    default_prevented: bool,
    mouse_position: Point<Pixels>,
    mouse_hit_test: HitTest,
    captured_hitbox: Option<HitboxId>,
    ongoing_scroll: OngoingScroll,
    modifiers: Modifiers,
    capslock: Capslock,
    scale_factor: f32,
    pub(crate) bounds_observers: SubscriberSet<(), AnyObserver>,
    appearance: WindowAppearance,
    pub(crate) appearance_observers: SubscriberSet<(), AnyObserver>,
    active: Rc<Cell<bool>>,
    hovered: Rc<Cell<bool>>,
    pub(crate) needs_present: Rc<Cell<bool>>,
    pub(crate) last_input_timestamp: Rc<Cell<Instant>>,
    last_input_modality: InputModality,
    pub(crate) refreshing: bool,
    request_frame_immediately: bool,
    pub(crate) activation_observers: SubscriberSet<(), AnyObserver>,
    pub(crate) focus: Option<FocusId>,
    pub(crate) focus_generation: u64,
    focus_lost_path: SmallVec<[FocusId; 8]>,
    focus_enabled: bool,
    pending_input: Option<PendingInput>,
    pending_input_changed_scheduled: bool,
    pending_modifier: ModifierState,
    pub(crate) pending_input_observers: SubscriberSet<(), AnyObserver>,
    prompt: Option<RenderablePromptHandle>,
    pub(crate) client_inset: Option<Pixels>,
    title: Option<SharedString>,
    is_resizable: bool,
    is_minimizable: bool,
    #[cfg(any(feature = "inspector", debug_assertions))]
    inspector: Option<Entity<Inspector>>,
    #[cfg(feature = "frame-trace")]
    frame_trace_logical_frame_id: u64,
    #[cfg(feature = "frame-trace")]
    frame_trace_input_sequence_id: u64,
    #[cfg(feature = "frame-trace")]
    frame_trace_display_tick: Rc<Cell<Option<crate::frame_trace::FrameTraceDisplayTick>>>,
    #[cfg(feature = "testing-hooks")]
    testing_frame_id: u64,
    #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
    testing_animation_clock: Option<Duration>,
    #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
    testing_reduced_motion: bool,
}

#[derive(Clone, Debug, Default)]
struct ModifierState {
    modifiers: Modifiers,
    saw_other_input: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DrawPhase {
    None,
    Prepaint,
    Paint,
    Focus,
}

#[derive(Default, Debug)]
struct PendingInput {
    keystrokes: SmallVec<[Keystroke; 1]>,
    focus: Option<FocusId>,
    timer: Option<Task<()>>,
    needs_timeout: bool,
}

pub(crate) struct ElementStateBox {
    pub(crate) inner: Box<dyn Any>,
    #[cfg(debug_assertions)]
    pub(crate) type_name: &'static str,
}

fn default_bounds(display_id: Option<DisplayId>, cx: &mut App) -> WindowBounds {
    // TODO, BUG: if you open a window with the currently active window
    // on the stack, this will erroneously fallback to `None`
    //
    // TODO these should be the initial window bounds not considering maximized/fullscreen
    let active_window_bounds = cx
        .active_window()
        .and_then(|w| w.update(cx, |_, window, _| window.window_bounds()).ok());

    const CASCADE_OFFSET: f32 = 25.0;

    let display = display_id
        .map(|id| cx.find_display(id))
        .unwrap_or_else(|| cx.primary_display());

    let default_placement = || Bounds::new(point(px(0.), px(0.)), DEFAULT_WINDOW_SIZE);

    // Use visible_bounds to exclude taskbar/dock areas
    let display_bounds = display
        .as_ref()
        .map(|d| d.visible_bounds())
        .unwrap_or_else(default_placement);

    let (
        Bounds {
            origin: base_origin,
            size: base_size,
        },
        window_bounds_ctor,
    ): (_, fn(Bounds<Pixels>) -> WindowBounds) = match active_window_bounds {
        Some(bounds) => match bounds {
            WindowBounds::Windowed(bounds) => (bounds, WindowBounds::Windowed),
            WindowBounds::Maximized(bounds) => (bounds, WindowBounds::Maximized),
            WindowBounds::Fullscreen(bounds) => (bounds, WindowBounds::Fullscreen),
        },
        None => (
            display
                .as_ref()
                .map(|d| d.default_bounds())
                .unwrap_or_else(default_placement),
            WindowBounds::Windowed,
        ),
    };

    let cascade_offset = point(px(CASCADE_OFFSET), px(CASCADE_OFFSET));
    let proposed_origin = base_origin + cascade_offset;
    let proposed_bounds = Bounds::new(proposed_origin, base_size);

    let display_right = display_bounds.origin.x + display_bounds.size.width;
    let display_bottom = display_bounds.origin.y + display_bounds.size.height;
    let window_right = proposed_bounds.origin.x + proposed_bounds.size.width;
    let window_bottom = proposed_bounds.origin.y + proposed_bounds.size.height;

    let fits_horizontally = window_right <= display_right;
    let fits_vertically = window_bottom <= display_bottom;

    let final_origin = match (fits_horizontally, fits_vertically) {
        (true, true) => proposed_origin,
        (false, true) => point(display_bounds.origin.x, base_origin.y),
        (true, false) => point(base_origin.x, display_bounds.origin.y),
        (false, false) => display_bounds.origin,
    };
    window_bounds_ctor(Bounds::new(final_origin, base_size))
}

#[cfg(feature = "frame-trace")]
fn record_frame_trace_scene_event(kind: crate::frame_trace::FrameTraceEventKind, scene: &Scene) {
    if !crate::frame_trace::is_detailed_enabled() {
        return;
    }
    let mut event = crate::frame_trace::FrameTraceEvent::now(kind);
    scene.populate_frame_trace_event(&mut event);
    crate::frame_trace::record(event);
}

impl Window {
    pub(crate) fn new(
        handle: AnyWindowHandle,
        options: WindowOptions,
        cx: &mut App,
    ) -> Result<Self> {
        let WindowOptions {
            window_bounds,
            titlebar,
            focus,
            show,
            kind,
            is_movable,
            app_owns_titlebar_drag,
            is_resizable,
            is_minimizable,
            display_id,
            window_background,
            app_id,
            window_min_size,
            window_decorations,
            #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
            tabbing_identifier,
        } = options;

        let title = titlebar
            .as_ref()
            .and_then(|titlebar| titlebar.title.clone());
        let window_bounds = window_bounds.unwrap_or_else(|| default_bounds(display_id, cx));
        let mut platform_window = cx.platform.open_window(
            handle,
            WindowParams {
                bounds: window_bounds.get_bounds(),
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
                #[cfg(target_os = "macos")]
                tabbing_identifier,
            },
        )?;

        let tab_bar_visible = platform_window.tab_bar_visible();
        SystemWindowTabController::init_visible(cx, tab_bar_visible);
        if let Some(tabs) = platform_window.tabbed_windows() {
            SystemWindowTabController::add_tab(cx, handle.window_id(), tabs);
        }

        let display_id = platform_window.display().map(|display| display.id());
        let sprite_atlas = platform_window.sprite_atlas();
        let mouse_position = platform_window.mouse_position();
        let modifiers = platform_window.modifiers();
        let capslock = platform_window.capslock();
        let content_size = platform_window.content_size();
        let scale_factor = platform_window.scale_factor();
        let appearance = platform_window.appearance();
        let text_system = Arc::new(WindowTextSystem::new(cx.text_system().clone()));
        let invalidator = WindowInvalidator::new();
        let active = Rc::new(Cell::new(platform_window.is_active()));
        let hovered = Rc::new(Cell::new(platform_window.is_hovered()));
        let needs_present = Rc::new(Cell::new(false));
        let next_frame_callbacks: Rc<RefCell<Vec<FrameCallback>>> = Default::default();
        let last_input_timestamp = Rc::new(Cell::new(Instant::now()));
        #[cfg(feature = "frame-trace")]
        let frame_trace_display_tick = Rc::new(Cell::new(None));

        platform_window
            .request_decorations(window_decorations.unwrap_or(WindowDecorations::Server));
        platform_window.set_background_appearance(window_background);

        match window_bounds {
            WindowBounds::Fullscreen(_) => platform_window.toggle_fullscreen(),
            WindowBounds::Maximized(_) => platform_window.zoom(),
            WindowBounds::Windowed(_) => {}
        }

        platform_window.on_close(Box::new({
            let window_id = handle.window_id();
            let mut cx = cx.to_async();
            move || {
                let _ = handle.update(&mut cx, |_, window, _| window.remove_window());
                let _ = cx.update(|cx| {
                    SystemWindowTabController::remove_tab(cx, window_id);
                });
            }
        }));
        platform_window.on_request_frame(Box::new({
            let mut cx = cx.to_async();
            let invalidator = invalidator.clone();
            let active = active.clone();
            let needs_present = needs_present.clone();
            let next_frame_callbacks = next_frame_callbacks.clone();
            let last_input_timestamp = last_input_timestamp.clone();
            #[cfg(feature = "frame-trace")]
            let frame_trace_display_tick = frame_trace_display_tick.clone();
            let keepalive_present = crate::keepalive_present::KeepalivePresentMode::global();
            let idle_wake = crate::idle_wake::IdleWakeConfig::global();
            let mut last_presented_at = Instant::now();
            move |request_frame_options| {
                #[cfg(feature = "frame-trace")]
                frame_trace_display_tick.set(request_frame_options.trace_display_tick);
                if !matches!(cx.update(|cx| cx.windows.contains_key(handle.id)), Ok(true)) {
                    return;
                }
                let next_frame_callbacks = next_frame_callbacks.take();
                if !next_frame_callbacks.is_empty() {
                    let removed = handle
                        .update(&mut cx, |_, window, cx| {
                            for callback in next_frame_callbacks {
                                callback(window, cx);
                            }
                            window.removed
                        })
                        .log_err();
                    if removed != Some(false) {
                        return;
                    }
                }

                // Keep presenting the current scene for 1 extra second since the
                // last input to prevent the display from underclocking the refresh rate.
                // Повтор, который ждал бы drawable, пропускается: иначе ввод ждёт за ним, и
                // новая сцена строится через такт (GPUI_KEEPALIVE_PRESENT=block — прежнее).
                // GPUI_IDLE_WAKE=heartbeat продлевает удержание редкими повторами показа,
                // и они тоже не ждут drawable.
                let keepalive = active.get()
                    && idle_wake.keepalive_due(
                        last_input_timestamp.get().elapsed(),
                        last_presented_at.elapsed(),
                    );
                let needs_present = keepalive_present.should_present(
                    request_frame_options.require_presentation || needs_present.get(),
                    keepalive,
                    request_frame_options.presentation_would_block,
                );

                if invalidator.is_dirty() || request_frame_options.force_render {
                    last_presented_at = Instant::now();
                    let removed = measure("frame duration", || {
                        handle
                            .update(&mut cx, |_, window, cx| {
                                if request_frame_options.force_render {
                                    window.refresh();
                                }
                                let arena_clear_needed = window.draw(cx);
                                window.present();
                                // drop the arena elements after present to reduce latency
                                arena_clear_needed.clear();
                                window.removed
                            })
                            .log_err()
                    });
                    if removed != Some(false) {
                        return;
                    }
                } else if needs_present {
                    last_presented_at = Instant::now();
                    let removed = handle
                        .update(&mut cx, |_, window, _| {
                            window.present();
                            window.removed
                        })
                        .log_err();
                    if removed != Some(false) {
                        return;
                    }
                }

                handle
                    .update(&mut cx, |_, window, cx| {
                        window.complete_frame(cx);
                    })
                    .log_err();
            }
        }));
        platform_window.on_resize(Box::new({
            let mut cx = cx.to_async();
            move |_, _| {
                handle
                    .update(&mut cx, |_, window, cx| window.bounds_changed(cx))
                    .log_err();
            }
        }));
        platform_window.on_moved(Box::new({
            let mut cx = cx.to_async();
            move || {
                handle
                    .update(&mut cx, |_, window, cx| window.bounds_changed(cx))
                    .log_err();
            }
        }));
        platform_window.on_appearance_changed(Box::new({
            let cx = cx.to_async();
            let foreground_executor = cx.foreground_executor().clone();
            move || {
                let mut cx = cx.clone();
                // Откладываем обновление: смена системной темы AppKit может синхронно
                // вызвать этот коллбэк, когда `App` уже заимствован.
                foreground_executor
                    .spawn(async move {
                        handle
                            .update(&mut cx, |_, window, cx| window.appearance_changed(cx))
                            .log_err();
                    })
                    .detach();
            }
        }));
        platform_window.on_active_status_change(Box::new({
            let mut cx = cx.to_async();
            move |active| {
                handle
                    .update(&mut cx, |_, window, cx| {
                        window.active.set(active);
                        window.modifiers = window.platform_window.modifiers();
                        window.capslock = window.platform_window.capslock();
                        window
                            .activation_observers
                            .clone()
                            .retain(&(), |callback| callback(window, cx));

                        window.bounds_changed(cx);
                        window.refresh();

                        SystemWindowTabController::update_last_active(cx, window.handle.id);
                    })
                    .log_err();
            }
        }));
        platform_window.on_hover_status_change(Box::new({
            let mut cx = cx.to_async();
            move |active| {
                handle
                    .update(&mut cx, |_, window, _| {
                        window.hovered.set(active);
                        window.refresh();
                    })
                    .log_err();
            }
        }));
        platform_window.on_accessibility_action({
            let mut cx = cx.to_async();
            Box::new(move |request| {
                handle
                    .update(&mut cx, |_, window, cx| {
                        window.handle_accessibility_action(&request, cx);
                    })
                    .log_err();
            })
        });
        platform_window.on_accessibility_activate({
            let mut cx = cx.to_async();
            Box::new(move || {
                handle
                    .update(&mut cx, |_, window, _| {
                        window.refresh();
                    })
                    .log_err();
            })
        });
        platform_window.on_input({
            let mut cx = cx.to_async();
            Box::new(move |event| {
                handle
                    .update(&mut cx, |_, window, cx| window.dispatch_event(event, cx))
                    .log_err()
                    .unwrap_or(DispatchEventResult::default())
            })
        });
        platform_window.on_hit_test_window_control({
            let mut cx = cx.to_async();
            Box::new(move || {
                handle
                    .update(&mut cx, |_, window, _cx| {
                        for (area, hitbox) in &window.rendered_frame.window_control_hitboxes {
                            if window.mouse_hit_test.ids.contains(&hitbox.id) {
                                return Some(*area);
                            }
                        }
                        None
                    })
                    .log_err()
                    .unwrap_or(None)
            })
        });
        platform_window.on_move_tab_to_new_window({
            let mut cx = cx.to_async();
            Box::new(move || {
                handle
                    .update(&mut cx, |_, _window, cx| {
                        SystemWindowTabController::move_tab_to_new_window(cx, handle.window_id());
                    })
                    .log_err();
            })
        });
        platform_window.on_merge_all_windows({
            let mut cx = cx.to_async();
            Box::new(move || {
                handle
                    .update(&mut cx, |_, _window, cx| {
                        SystemWindowTabController::merge_all_windows(cx, handle.window_id());
                    })
                    .log_err();
            })
        });
        platform_window.on_select_next_tab({
            let mut cx = cx.to_async();
            Box::new(move || {
                handle
                    .update(&mut cx, |_, _window, cx| {
                        SystemWindowTabController::select_next_tab(cx, handle.window_id());
                    })
                    .log_err();
            })
        });
        platform_window.on_select_previous_tab({
            let mut cx = cx.to_async();
            Box::new(move || {
                handle
                    .update(&mut cx, |_, _window, cx| {
                        SystemWindowTabController::select_previous_tab(cx, handle.window_id())
                    })
                    .log_err();
            })
        });
        platform_window.on_toggle_tab_bar({
            let mut cx = cx.to_async();
            Box::new(move || {
                handle
                    .update(&mut cx, |_, window, cx| {
                        let tab_bar_visible = window.platform_window.tab_bar_visible();
                        SystemWindowTabController::set_visible(cx, tab_bar_visible);
                    })
                    .log_err();
            })
        });

        if let Some(app_id) = app_id {
            platform_window.set_app_id(&app_id);
        }

        platform_window.map_window().unwrap();

        Ok(Window {
            handle,
            invalidator,
            removed: false,
            platform_window,
            display_id,
            sprite_atlas,
            text_system,
            rem_size: px(16.),
            rem_size_override_stack: SmallVec::new(),
            viewport_size: content_size,
            layout_engine: Some(TaffyLayoutEngine::new()),
            root: None,
            element_id_stack: SmallVec::default(),
            accessibility: Default::default(),
            text_style_stack: Vec::new(),
            rendered_entity_stack: Vec::new(),
            element_offset_stack: Vec::new(),
            content_mask_stack: Vec::new(),
            element_opacity: 1.0,
            element_transform: TransformationMatrix::unit(),
            requested_autoscroll: None,
            rendered_frame: Frame::new(DispatchTree::new(cx.keymap.clone(), cx.actions.clone())),
            next_frame: Frame::new(DispatchTree::new(cx.keymap.clone(), cx.actions.clone())),
            next_frame_callbacks,
            presented_frame_callbacks: Vec::new(),
            next_hitbox_id: HitboxId(0),
            next_tooltip_id: TooltipId::default(),
            tooltip_bounds: None,
            dirty_views: FxHashSet::default(),
            focus_listeners: SubscriberSet::new(),
            focus_lost_listeners: SubscriberSet::new(),
            default_prevented: true,
            mouse_position,
            mouse_hit_test: HitTest::default(),
            captured_hitbox: None,
            ongoing_scroll: OngoingScroll::default(),
            modifiers,
            capslock,
            scale_factor,
            bounds_observers: SubscriberSet::new(),
            appearance,
            appearance_observers: SubscriberSet::new(),
            active,
            hovered,
            needs_present,
            last_input_timestamp,
            last_input_modality: InputModality::Mouse,
            refreshing: false,
            request_frame_immediately: cfg!(target_os = "macos"),
            activation_observers: SubscriberSet::new(),
            focus: None,
            focus_generation: 0,
            focus_lost_path: SmallVec::new(),
            focus_enabled: true,
            pending_input: None,
            pending_input_changed_scheduled: false,
            pending_modifier: ModifierState::default(),
            pending_input_observers: SubscriberSet::new(),
            prompt: None,
            client_inset: None,
            title,
            is_resizable,
            is_minimizable,
            image_cache_stack: Vec::new(),
            #[cfg(any(feature = "inspector", debug_assertions))]
            inspector: None,
            #[cfg(feature = "frame-trace")]
            frame_trace_logical_frame_id: 0,
            #[cfg(feature = "frame-trace")]
            frame_trace_input_sequence_id: 0,
            #[cfg(feature = "frame-trace")]
            frame_trace_display_tick,
            #[cfg(feature = "testing-hooks")]
            testing_frame_id: 0,
            #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
            testing_animation_clock: None,
            #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
            testing_reduced_motion: false,
        })
    }

    pub(crate) fn new_focus_listener(
        &self,
        value: AnyWindowFocusListener,
    ) -> (Subscription, impl FnOnce() + use<>) {
        self.focus_listeners.insert((), value)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DispatchEventResult {
    pub propagate: bool,
    pub default_prevented: bool,
}

/// Indicates which region of the window is visible. Content falling outside of this mask will not be
/// rendered. Currently, only rectangular content masks are supported, but we give the mask its own type
/// to leave room to support more complex shapes in the future.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct ContentMask<P: Clone + Debug + Default + PartialEq> {
    /// The bounds
    pub bounds: Bounds<P>,
}

impl ContentMask<Pixels> {
    /// The mask is in screen space, so clip after transforming the element.
    pub(crate) fn visible_bounds(
        &self,
        bounds: Bounds<Pixels>,
        transform: TransformationMatrix,
        scale_factor: f32,
    ) -> Bounds<ScaledPixels> {
        transform
            .bounding_box(&bounds.scale(scale_factor))
            .intersect(&self.bounds.scale(scale_factor))
    }

    /// Scale the content mask's pixel units by the given scaling factor.
    pub fn scale(&self, factor: f32) -> ContentMask<ScaledPixels> {
        ContentMask {
            bounds: self.bounds.scale(factor),
        }
    }

    /// Intersect the content mask with the given content mask.
    pub fn intersect(&self, other: &Self) -> Self {
        let bounds = self.bounds.intersect(&other.bounds);
        ContentMask { bounds }
    }
}

impl Window {
    fn mark_view_dirty(&mut self, view_id: EntityId) {
        // Mark ancestor views as dirty. If already in the `dirty_views` set, then all its ancestors
        // should already be dirty.
        for view_id in self
            .rendered_frame
            .dispatch_tree
            .view_path_reversed(view_id)
        {
            if !self.dirty_views.insert(view_id) {
                break;
            }
        }
    }

    /// Registers a callback to be invoked when the window appearance changes.
    pub fn observe_window_appearance(
        &self,
        mut callback: impl FnMut(&mut Window, &mut App) + 'static,
    ) -> Subscription {
        let (subscription, activate) = self.appearance_observers.insert(
            (),
            Box::new(move |window, cx| {
                callback(window, cx);
                true
            }),
        );
        activate();
        subscription
    }

    /// Replaces the root entity of the window with a new one.
    pub fn replace_root<E>(
        &mut self,
        cx: &mut App,
        build_view: impl FnOnce(&mut Window, &mut Context<E>) -> E,
    ) -> Entity<E>
    where
        E: 'static + Render,
    {
        let view = cx.new(|cx| build_view(self, cx));
        self.root = Some(view.clone().into());
        self.refresh();
        view
    }

    /// Returns the root entity of the window, if it has one.
    pub fn root<E>(&self) -> Option<Option<Entity<E>>>
    where
        E: 'static + Render,
    {
        self.root
            .as_ref()
            .map(|view| view.clone().downcast::<E>().ok())
    }

    /// Obtain a handle to the window that belongs to this context.
    pub fn window_handle(&self) -> AnyWindowHandle {
        self.handle
    }

    /// Mark the window as dirty, scheduling it to be redrawn on the next frame.
    pub fn refresh(&mut self) {
        #[cfg(feature = "frame-trace")]
        let frame_trace_was_dirty =
            crate::frame_trace::is_detailed_enabled().then(|| self.invalidator.is_dirty());
        let not_drawing = self.invalidator.not_drawing();
        if not_drawing {
            self.refreshing = true;
            self.invalidator.set_dirty(true);
            if self.request_frame_immediately {
                self.platform_window.request_frame();
            }
        }
        #[cfg(feature = "frame-trace")]
        if let Some(was_dirty) = frame_trace_was_dirty {
            record_frame_trace_invalidation(
                2,
                was_dirty,
                !not_drawing,
                if not_drawing {
                    0
                } else {
                    self.frame_trace_logical_frame_id
                },
            );
        }
    }

    /// Returns the logical frame currently being built for diagnostic correlation.
    #[cfg(feature = "frame-trace")]
    pub fn frame_trace_logical_frame_id(&self) -> u64 {
        self.frame_trace_logical_frame_id
    }

    /// Assigns the latest Canvas input that is visibly reflected by the frame being built.
    #[cfg(feature = "frame-trace")]
    pub fn frame_trace_set_input_sequence_id(&mut self, input_sequence_id: u64) {
        self.frame_trace_input_sequence_id = input_sequence_id;
        self.next_frame.scene.set_frame_trace_correlation(
            self.frame_trace_logical_frame_id,
            input_sequence_id,
            self.frame_trace_display_tick.get(),
        );
    }

    /// Returns the exact DisplayLink tick associated with the active frame request.
    #[cfg(feature = "frame-trace")]
    pub fn presentation_diagnostic_display_tick(
        &self,
    ) -> Option<crate::frame_trace::FrameTraceDisplayTick> {
        self.frame_trace_display_tick.get()
    }
    /// Attaches a causal Canvas token to the logical frame currently being built.
    #[cfg(feature = "frame-trace")]
    pub fn set_next_presentation_diagnostic_token(
        &mut self,
        token: crate::frame_trace::PresentationToken,
    ) {
        self.next_frame
            .scene
            .set_frame_trace_presentation_token(token);
    }

    /// Delays a calibration frame by an exact number of distinct DisplayLink ticks.
    #[cfg(feature = "frame-trace")]
    pub fn set_next_presentation_diagnostic_hold_ticks(&mut self, hold_ticks: u8) {
        assert!(
            matches!(hold_ticks, 0 | 2 | 3),
            "diagnostic hold accepts only 0, 2, or 3 ticks"
        );
        self.next_frame
            .scene
            .set_frame_trace_diagnostic_hold_ticks(hold_ticks);
    }

    /// Close this window.
    pub fn remove_window(&mut self) {
        self.removed = true;
    }

    /// Obtain the currently focused [`FocusHandle`]. If no elements are focused, returns `None`.
    pub fn focused(&self, cx: &App) -> Option<FocusHandle> {
        self.focus
            .and_then(|id| FocusHandle::for_id(id, &cx.focus_handles))
    }

    /// Move focus to the element associated with the given [`FocusHandle`].
    pub fn focus(&mut self, handle: &FocusHandle) {
        if !self.focus_enabled || self.focus == Some(handle.id) {
            return;
        }

        self.focus = Some(handle.id);
        self.focus_generation = self.focus_generation.wrapping_add(1);
        self.clear_pending_keystrokes();
        self.refresh();
    }

    /// Remove focus from all elements within this context's window.
    pub fn blur(&mut self) {
        self.clear_pending_keystrokes();

        if !self.focus_enabled {
            return;
        }

        if self.focus.is_some() {
            self.focus_generation = self.focus_generation.wrapping_add(1);
        }
        self.focus = None;
        self.refresh();
    }

    /// While focus-lost listeners are being dispatched, returns the closest ancestor of the
    /// previously focused element that can still receive focus, making it a suitable target
    /// for focus restoration. Returns `None` at all other times, or when no such ancestor exists.
    pub fn focus_lost_restore_target(&self, cx: &App) -> Option<FocusHandle> {
        let (_leaf, ancestors) = self.focus_lost_path.split_last()?;
        ancestors.iter().rev().find_map(|id| {
            self.rendered_frame.dispatch_tree.focusable_node_id(*id)?;
            FocusHandle::for_id(*id, &cx.focus_handles)
        })
    }

    /// Blur the window and don't allow anything in it to be focused again.
    pub fn disable_focus(&mut self) {
        self.blur();
        self.focus_enabled = false;
    }

    /// Move focus to next tab stop.
    pub fn focus_next(&mut self) {
        self.advance_tab_focus(true);
    }

    /// Move focus to previous tab stop.
    pub fn focus_prev(&mut self) {
        self.advance_tab_focus(false);
    }

    fn advance_tab_focus(&mut self, forward: bool) {
        if !self.focus_enabled {
            return;
        }

        let frame = &self.rendered_frame;
        let mut cursor = self.focus;
        let mut first_skipped = None;
        loop {
            let candidate = if forward {
                frame.tab_stops.next(cursor.as_ref())
            } else {
                frame.tab_stops.prev(cursor.as_ref())
            };
            let Some(handle) = candidate else {
                return;
            };

            if !frame
                .tab_stops
                .is_suppressed(handle.id, &frame.dispatch_tree)
            {
                self.focus(&handle);
                return;
            }
            // A window may contain only suppressed tab stops.
            if first_skipped == Some(handle.id) {
                return;
            }
            first_skipped.get_or_insert(handle.id);
            cursor = Some(handle.id);
        }
    }

    /// Accessor for the text system.
    pub fn text_system(&self) -> &Arc<WindowTextSystem> {
        &self.text_system
    }

    /// The current text style. Which is composed of all the style refinements provided to `with_text_style`.
    pub fn text_style(&self) -> TextStyle {
        let mut style = TextStyle::default();
        for refinement in &self.text_style_stack {
            style.refine(refinement);
        }
        style
    }

    /// Check if the platform window is maximized.
    ///
    /// On some platforms (namely Windows) this is different than the bounds being the size of the display
    pub fn is_maximized(&self) -> bool {
        self.platform_window.is_maximized()
    }

    /// request a certain window decoration (Wayland)
    pub fn request_decorations(&self, decorations: WindowDecorations) {
        self.platform_window.request_decorations(decorations);
    }

    /// Start a window resize operation (Wayland)
    pub fn start_window_resize(&self, edge: ResizeEdge) {
        if self.is_resizable {
            self.platform_window.start_window_resize(edge);
        }
    }

    /// Returns whether this window can be resized by the user.
    pub fn is_resizable(&self) -> bool {
        self.is_resizable
    }

    /// Returns whether this window can be minimized by the user.
    pub fn is_minimizable(&self) -> bool {
        self.is_minimizable
    }

    /// Shows or hides the window.
    pub fn set_visible(&self, visible: bool) {
        self.platform_window.set_visible(visible);
    }

    /// Requests user attention for this window when it is not active.
    pub fn request_attention(&self) {
        self.platform_window.request_attention();
    }

    /// Toggles borderless simple fullscreen mode on macOS without creating a separate Space.
    pub fn toggle_simple_fullscreen(&self) {
        self.platform_window.toggle_simple_fullscreen();
    }

    /// Returns whether the window is currently in simple fullscreen mode.
    pub fn is_simple_fullscreen(&self) -> bool {
        self.platform_window.is_simple_fullscreen()
    }

    /// Sets the document path represented by the window (for example, the macOS titlebar proxy icon).
    pub fn set_document_path(&self, path: Option<&std::path::Path>) {
        self.platform_window.set_document_path(path);
    }

    /// Plays the platform's default alert sound.
    pub fn play_system_bell(&self) {
        self.platform_window.play_system_bell();
    }

    /// Return the `WindowBounds` to indicate that how a window should be opened
    /// after it has been closed
    pub fn window_bounds(&self) -> WindowBounds {
        self.platform_window.window_bounds()
    }

    /// Return the `WindowBounds` excluding insets (Wayland and X11)
    pub fn inner_window_bounds(&self) -> WindowBounds {
        self.platform_window.inner_window_bounds()
    }

    /// Dispatch the given action on the currently focused element.
    pub fn dispatch_action(&mut self, action: Box<dyn Action>, cx: &mut App) {
        let focus_id = self.focused(cx).map(|handle| handle.id);

        let window = self.handle;
        cx.defer(move |cx| {
            window
                .update(cx, |_, window, cx| {
                    if window.rendered_frame.dispatch_tree.is_empty() {
                        window.draw(cx).clear();
                    }
                    let node_id = window.focus_node_id_in_rendered_frame(focus_id);
                    window.dispatch_action_on_node(node_id, action.as_ref(), cx);
                })
                .log_err();
        })
    }

    pub(crate) fn dispatch_keystroke_observers(
        &mut self,
        event: &dyn Any,
        action: Option<Box<dyn Action>>,
        context_stack: Vec<KeyContext>,
        cx: &mut App,
    ) {
        let Some(key_down_event) = event.downcast_ref::<KeyDownEvent>() else {
            return;
        };

        cx.keystroke_observers.clone().retain(&(), move |callback| {
            (callback)(
                &KeystrokeEvent {
                    keystroke: key_down_event.keystroke.clone(),
                    action: action.as_ref().map(|action| action.boxed_clone()),
                    context_stack: context_stack.clone(),
                },
                self,
                cx,
            )
        });
    }

    pub(crate) fn dispatch_keystroke_interceptors(
        &mut self,
        event: &dyn Any,
        context_stack: Vec<KeyContext>,
        cx: &mut App,
    ) {
        let Some(key_down_event) = event.downcast_ref::<KeyDownEvent>() else {
            return;
        };

        cx.keystroke_interceptors
            .clone()
            .retain(&(), move |callback| {
                (callback)(
                    &KeystrokeEvent {
                        keystroke: key_down_event.keystroke.clone(),
                        action: None,
                        context_stack: context_stack.clone(),
                    },
                    self,
                    cx,
                )
            });
    }

    /// Schedules the given function to be run at the end of the current effect cycle, allowing entities
    /// that are currently on the stack to be returned to the app.
    pub fn defer(&self, cx: &mut App, f: impl FnOnce(&mut Window, &mut App) + 'static) {
        let handle = self.handle;
        cx.defer(move |cx| {
            handle.update(cx, |_, window, cx| f(window, cx)).ok();
        });
    }

    /// Subscribe to events emitted by a entity.
    /// The entity to which you're subscribing must implement the [`EventEmitter`] trait.
    /// The callback will be invoked a handle to the emitting entity, the event, and a window context for the current window.
    pub fn observe<T: 'static>(
        &mut self,
        observed: &Entity<T>,
        cx: &mut App,
        mut on_notify: impl FnMut(Entity<T>, &mut Window, &mut App) + 'static,
    ) -> Subscription {
        let entity_id = observed.entity_id();
        let observed = observed.downgrade();
        let window_handle = self.handle;
        cx.new_observer(
            entity_id,
            Box::new(move |cx| {
                window_handle
                    .update(cx, |_, window, cx| {
                        if let Some(handle) = observed.upgrade() {
                            on_notify(handle, window, cx);
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false)
            }),
        )
    }

    /// Subscribe to events emitted by a entity.
    /// The entity to which you're subscribing must implement the [`EventEmitter`] trait.
    /// The callback will be invoked a handle to the emitting entity, the event, and a window context for the current window.
    pub fn subscribe<Emitter, Evt>(
        &mut self,
        entity: &Entity<Emitter>,
        cx: &mut App,
        mut on_event: impl FnMut(Entity<Emitter>, &Evt, &mut Window, &mut App) + 'static,
    ) -> Subscription
    where
        Emitter: EventEmitter<Evt>,
        Evt: 'static,
    {
        let entity_id = entity.entity_id();
        let handle = entity.downgrade();
        let window_handle = self.handle;
        cx.new_subscription(
            entity_id,
            (
                TypeId::of::<Evt>(),
                Box::new(move |event, cx| {
                    window_handle
                        .update(cx, |_, window, cx| {
                            if let Some(entity) = handle.upgrade() {
                                let event = event.downcast_ref().expect("invalid event type");
                                on_event(entity, event, window, cx);
                                true
                            } else {
                                false
                            }
                        })
                        .unwrap_or(false)
                }),
            ),
        )
    }

    /// Register a callback to be invoked when the given `Entity` is released.
    pub fn observe_release<T>(
        &self,
        entity: &Entity<T>,
        cx: &mut App,
        mut on_release: impl FnOnce(&mut T, &mut Window, &mut App) + 'static,
    ) -> Subscription
    where
        T: 'static,
    {
        let entity_id = entity.entity_id();
        let window_handle = self.handle;
        let (subscription, activate) = cx.release_listeners.insert(
            entity_id,
            Box::new(move |entity, cx| {
                let entity = entity.downcast_mut().expect("invalid entity type");
                let _ = window_handle.update(cx, |_, window, cx| on_release(entity, window, cx));
            }),
        );
        activate();
        subscription
    }

    /// Creates an [`AsyncWindowContext`], which has a static lifetime and can be held across
    /// await points in async code.
    pub fn to_async(&self, cx: &App) -> AsyncWindowContext {
        AsyncWindowContext::new_context(cx.to_async(), self.handle)
    }

    /// Schedule the given closure to be run directly after the current frame is rendered.
    pub fn on_next_frame(&self, callback: impl FnOnce(&mut Window, &mut App) + 'static) {
        RefCell::borrow_mut(&self.next_frame_callbacks).push(Box::new(callback));
    }

    /// Runs once after Metal confirms that a subsequently submitted frame was presented.
    pub fn on_next_presented_frame(
        &mut self,
        callback: impl FnOnce(FramePresentationSample, &mut Window, &mut App) + 'static,
    ) {
        self.presented_frame_callbacks.push(Box::new(callback));
    }

    /// Schedule a frame to be drawn on the next animation frame.
    ///
    /// This is useful for elements that need to animate continuously, such as a video player or an animated GIF.
    /// It will cause the window to redraw on the next frame, even if no other changes have occurred.
    ///
    /// If called from within a view, it will notify that view on the next frame. Otherwise, it will refresh the entire window.
    pub fn request_animation_frame(&self) {
        let entity = self.current_view();
        self.on_next_frame(move |_, cx| cx.notify(entity));
    }

    /// Spawn the future returned by the given closure on the application thread pool.
    /// The closure is provided a handle to the current window and an `AsyncWindowContext` for
    /// use within your future.
    #[track_caller]
    pub fn spawn<AsyncFn, R>(&self, cx: &App, f: AsyncFn) -> Task<R>
    where
        R: 'static,
        AsyncFn: AsyncFnOnce(&mut AsyncWindowContext) -> R + 'static,
    {
        let handle = self.handle;
        cx.spawn(async move |app| {
            let mut async_window_cx = AsyncWindowContext::new_context(app.clone(), handle);
            f(&mut async_window_cx).await
        })
    }

    /// Spawn the future returned by the given closure on the application thread
    /// pool, with the given priority. The closure is provided a handle to the
    /// current window and an `AsyncWindowContext` for use within your future.
    #[track_caller]
    pub fn spawn_with_priority<AsyncFn, R>(
        &self,
        priority: Priority,
        cx: &App,
        f: AsyncFn,
    ) -> Task<R>
    where
        R: 'static,
        AsyncFn: AsyncFnOnce(&mut AsyncWindowContext) -> R + 'static,
    {
        let handle = self.handle;
        cx.spawn_with_priority(priority, async move |app| {
            let mut async_window_cx = AsyncWindowContext::new_context(app.clone(), handle);
            f(&mut async_window_cx).await
        })
    }

    fn bounds_changed(&mut self, cx: &mut App) {
        self.scale_factor = self.platform_window.scale_factor();
        self.viewport_size = self.platform_window.content_size();
        self.display_id = self.platform_window.display().map(|display| display.id());
        self.mouse_position = self.platform_window.mouse_position();

        self.refresh();

        self.bounds_observers
            .clone()
            .retain(&(), |callback| callback(self, cx));
    }

    /// Returns the bounds of the current window in the global coordinate space, which could span across multiple displays.
    pub fn bounds(&self) -> Bounds<Pixels> {
        self.platform_window.bounds()
    }

    /// Set the content size of the window.
    pub fn resize(&mut self, size: Size<Pixels>) {
        self.platform_window.resize(size);
    }

    /// Returns whether or not the window is currently fullscreen
    pub fn is_fullscreen(&self) -> bool {
        self.platform_window.is_fullscreen()
    }

    pub(crate) fn appearance_changed(&mut self, cx: &mut App) {
        self.appearance = self.platform_window.appearance();

        self.appearance_observers
            .clone()
            .retain(&(), |callback| callback(self, cx));
    }

    /// Returns the appearance of the current window.
    pub fn appearance(&self) -> WindowAppearance {
        self.appearance
    }

    /// Returns the size of the drawable area within the window.
    pub fn viewport_size(&self) -> Size<Pixels> {
        self.viewport_size
    }

    /// Returns whether this window is focused by the operating system (receiving key events).
    pub fn is_window_active(&self) -> bool {
        self.active.get()
    }

    /// Returns whether this window is considered to be the window
    /// that currently owns the mouse cursor.
    /// On mac, this is equivalent to `is_window_active`.
    pub fn is_window_hovered(&self) -> bool {
        if cfg!(any(
            target_os = "windows",
            target_os = "linux",
            target_os = "freebsd"
        )) {
            self.hovered.get()
        } else {
            self.is_window_active()
        }
    }

    /// Toggle zoom on the window.
    pub fn zoom_window(&self) {
        self.platform_window.zoom();
    }

    /// Opens the native title bar context menu, useful when implementing client side decorations (Wayland and X11)
    pub fn show_window_menu(&self, position: Point<Pixels>) {
        self.platform_window.show_window_menu(position)
    }

    /// Handle window movement for Linux and macOS.
    /// Initiates a native operating-system file drag-out session (for example, dragging
    /// attachments out of the window into Finder on macOS).
    ///
    /// Any active in-app GPUI drag is cancelled before handing off to the OS.
    pub fn start_file_drag(
        &mut self,
        paths: &[std::path::PathBuf],
        cx: &mut App,
    ) -> anyhow::Result<()> {
        cx.stop_active_drag(self);
        self.platform_window.start_file_drag(paths)
    }

    /// Tells the compositor to take control of window movement (Wayland and X11)
    ///
    /// Events may not be received during a move operation.
    pub fn start_window_move(&self) {
        self.platform_window.start_window_move()
    }

    /// When using client side decorations, set this to the width of the invisible decorations (Wayland and X11)
    pub fn set_client_inset(&mut self, inset: Pixels) {
        self.client_inset = Some(inset);
        self.platform_window.set_client_inset(inset);
    }

    /// Returns the client_inset value by [`Self::set_client_inset`].
    pub fn client_inset(&self) -> Option<Pixels> {
        self.client_inset
    }

    /// Returns whether the title bar window controls need to be rendered by the application (Wayland and X11)
    pub fn window_decorations(&self) -> Decorations {
        self.platform_window.window_decorations()
    }

    /// Returns which window controls are currently visible (Wayland)
    pub fn window_controls(&self) -> WindowControls {
        self.platform_window.window_controls()
    }

    /// Updates the window's title at the platform level.
    pub fn set_window_title(&mut self, title: &str) {
        self.title = Some(SharedString::new(title));
        self.platform_window.set_title(title);
    }

    /// Sets the position of the macOS traffic light buttons.
    #[cfg(target_os = "macos")]
    pub fn set_traffic_light_position(&self, position: Point<Pixels>) {
        self.platform_window.set_traffic_light_position(position);
    }

    /// Sets the application identifier.
    pub fn set_app_id(&mut self, app_id: &str) {
        self.platform_window.set_app_id(app_id);
    }

    /// Sets the window background appearance.
    pub fn set_background_appearance(&self, background_appearance: WindowBackgroundAppearance) {
        self.platform_window
            .set_background_appearance(background_appearance);
    }

    /// Mark the window as dirty at the platform level.
    pub fn set_window_edited(&mut self, edited: bool) {
        self.platform_window.set_edited(edited);
    }

    /// Determine the display on which the window is visible.
    pub fn display(&self, cx: &App) -> Option<Rc<dyn PlatformDisplay>> {
        cx.platform
            .displays()
            .into_iter()
            .find(|display| Some(display.id()) == self.display_id)
    }

    /// Show the platform character palette.
    pub fn show_character_palette(&self) {
        self.platform_window.show_character_palette();
    }

    /// The scale factor of the display associated with the window. For example, it could
    /// return 2.0 for a "retina" display, indicating that each logical pixel should actually
    /// be rendered as two pixels on screen.
    pub fn scale_factor(&self) -> f32 {
        self.scale_factor
    }

    /// Rounds a logical value to the nearest device pixel.
    #[inline]
    pub fn pixel_snap(&self, value: Pixels) -> Pixels {
        px(crate::util::round_to_device_pixel(value.0, self.scale_factor()) / self.scale_factor())
    }

    /// Returns whether a prompt rendered by GPUI is currently active in this window.
    pub fn has_active_prompt(&self) -> bool {
        self.prompt.is_some()
    }

    /// Looks up an exact raster tile revision in the active platform renderer.
    pub fn raster_tile_lookup(
        &self,
        cache: &RasterCacheHandle,
        key: RasterTileKey,
        revision: RasterTileRevision,
    ) -> RasterTileLookup {
        self.platform_window
            .raster_tile_lookup(cache, key, revision)
    }

    /// Returns renderer-owned resource counters for one raster cache.
    pub fn raster_cache_stats(&self, cache: &RasterCacheHandle) -> RasterCacheStats {
        self.platform_window.raster_cache_stats(cache)
    }

    /// Drains camera transforms confirmed by the platform presentation layer.
    pub fn take_raster_compositor_presentation_samples(
        &self,
    ) -> Vec<RasterCompositorPresentationSample> {
        self.platform_window
            .take_raster_compositor_presentation_samples()
    }

    /// Immediately latches the latest camera transform into an existing platform surface.
    pub fn latch_raster_compositor_transform(
        &self,
        handle: &crate::RasterCompositorTransformHandle,
    ) -> bool {
        self.platform_window
            .latch_raster_compositor_transform(handle)
    }

    /// Releases all platform resources associated with one raster cache.
    pub fn release_raster_cache(&self, cache: &RasterCacheHandle) {
        self.platform_window.release_raster_cache(cache);
    }

    /// The size of an em for the base font of the application. Adjusting this value allows the
    /// UI to scale, just like zooming a web page.
    pub fn rem_size(&self) -> Pixels {
        self.rem_size_override_stack
            .last()
            .copied()
            .unwrap_or(self.rem_size)
    }

    /// Sets the size of an em for the base font of the application. Adjusting this value allows the
    /// UI to scale, just like zooming a web page.
    pub fn set_rem_size(&mut self, rem_size: impl Into<Pixels>) {
        self.rem_size = rem_size.into();
    }

    /// Acquire a globally unique identifier for the given ElementId.
    /// Only valid for the duration of the provided closure.
    pub fn with_global_id<R>(
        &mut self,
        element_id: ElementId,
        f: impl FnOnce(&GlobalElementId, &mut Self) -> R,
    ) -> R {
        self.element_id_stack.push(element_id);
        let global_id = GlobalElementId(Arc::from(&*self.element_id_stack));

        let result = f(&global_id, self);
        self.element_id_stack.pop();
        result
    }

    /// Executes the provided function with the specified rem size.
    ///
    /// This method must only be called as part of element drawing.
    // This function is called in a highly recursive manner in editor
    // prepainting, make sure its inlined to reduce the stack burden
    #[inline]
    pub fn with_rem_size<F, R>(&mut self, rem_size: Option<impl Into<Pixels>>, f: F) -> R
    where
        F: FnOnce(&mut Self) -> R,
    {
        self.invalidator.debug_assert_paint_or_prepaint();

        if let Some(rem_size) = rem_size {
            self.rem_size_override_stack.push(rem_size.into());
            let result = f(self);
            self.rem_size_override_stack.pop();
            result
        } else {
            f(self)
        }
    }

    /// The line height associated with the current text style.
    pub fn line_height(&self) -> Pixels {
        self.text_style().line_height_in_pixels(self.rem_size())
    }

    /// Call to prevent the default action of an event. Currently only used to prevent
    /// parent elements from becoming focused on mouse down.
    pub fn prevent_default(&mut self) {
        self.default_prevented = true;
    }

    /// Obtain whether default has been prevented for the event currently being dispatched.
    pub fn default_prevented(&self) -> bool {
        self.default_prevented
    }

    /// Determine whether the given action is available along the dispatch path to the currently focused element.
    pub fn is_action_available(&self, action: &dyn Action, cx: &App) -> bool {
        if self.rendered_frame.dispatch_tree.is_empty() {
            return false;
        }
        let node_id =
            self.focus_node_id_in_rendered_frame(self.focused(cx).map(|handle| handle.id));
        self.rendered_frame
            .dispatch_tree
            .is_action_available(action, node_id)
    }

    /// Determine whether the given action is available along the dispatch path to `focus_handle`.
    pub fn is_action_available_in(&self, action: &dyn Action, focus_handle: &FocusHandle) -> bool {
        if self.rendered_frame.dispatch_tree.is_empty() {
            return false;
        }
        let node_id = self.focus_node_id_in_rendered_frame(Some(focus_handle.id));
        self.rendered_frame
            .dispatch_tree
            .is_action_available(action, node_id)
    }

    /// Captures pointer hover/hit-test state for `hitbox_id` until [`Self::release_pointer`] or `MouseUp`.
    pub fn capture_pointer(&mut self, hitbox_id: HitboxId) {
        self.captured_hitbox = Some(hitbox_id);
    }

    /// Releases any active pointer capture set via [`Self::capture_pointer`].
    pub fn release_pointer(&mut self) {
        self.captured_hitbox = None;
    }

    /// Returns the hitbox currently capturing the pointer, if any.
    pub fn captured_hitbox(&self) -> Option<HitboxId> {
        self.captured_hitbox
    }

    /// Resolves and locks the dominant [`ScrollAxis`] for an ongoing trackpad or wheel gesture,
    /// preserving the locked axis across macOS momentum events.
    pub fn resolve_ongoing_scroll_axis(
        &mut self,
        touch_phase: crate::TouchPhase,
        delta: Point<Pixels>,
    ) -> Option<ScrollAxis> {
        self.ongoing_scroll
            .resolve_axis(touch_phase, delta, Instant::now())
    }

    /// The position of the mouse relative to the window.
    pub fn mouse_position(&self) -> Point<Pixels> {
        self.mouse_position
    }

    /// Performs a hit test against the most recently rendered frame at `position`.
    pub fn hit_test(&self, position: Point<Pixels>) -> HitTest {
        self.rendered_frame.hit_test(position)
    }

    /// Returns the current hit test at the last known mouse cursor position.
    pub fn current_hit_test(&self) -> &HitTest {
        &self.mouse_hit_test
    }

    /// Returns the rendered [`Hitbox`] entries at `position` in front-to-back order,
    /// stopping at the first [`HitboxBehavior::BlockMouse`] hitbox.
    pub fn hit_test_hitboxes(&self, position: Point<Pixels>) -> SmallVec<[Hitbox; 8]> {
        let mut hitboxes = SmallVec::new();
        for hitbox in self.rendered_frame.hitboxes.iter().rev() {
            let bounds = hitbox.bounds.intersect(&hitbox.content_mask.bounds);
            if bounds.contains(&position) {
                let blocks_mouse = hitbox.behavior == HitboxBehavior::BlockMouse;
                hitboxes.push(hitbox.clone());
                if blocks_mouse {
                    break;
                }
            }
        }
        hitboxes
    }

    /// Returns the clipped bounds of a rendered hitbox by its [`HitboxId`], if present.
    pub fn hitbox_bounds(&self, hitbox_id: HitboxId) -> Option<Bounds<Pixels>> {
        self.rendered_frame
            .hitboxes
            .iter()
            .find(|hitbox| hitbox.id == hitbox_id)
            .map(|hitbox| hitbox.bounds.intersect(&hitbox.content_mask.bounds))
    }

    /// The current state of the keyboard's modifiers
    pub fn modifiers(&self) -> Modifiers {
        self.modifiers
    }

    /// Returns true if the last input event was keyboard-based (key press, tab navigation, etc.)
    /// This is used for focus-visible styling to show focus indicators only for keyboard navigation.
    pub fn last_input_was_keyboard(&self) -> bool {
        self.last_input_modality == InputModality::Keyboard
    }

    /// The current state of the keyboard's capslock
    pub fn capslock(&self) -> Capslock {
        self.capslock
    }

    fn complete_frame(&mut self, cx: &mut App) {
        self.platform_window.completed_frame();
        let samples = self.platform_window.take_presented_frame_samples();
        for sample in samples {
            if self.presented_frame_callbacks.is_empty() {
                break;
            }
            let callback = self.presented_frame_callbacks.remove(0);
            callback(sample, self, cx);
        }
    }

    /// Produces a new frame and assigns it to `rendered_frame`. To actually show
    /// the contents of the new [`Scene`], use [`Self::present`].
    #[profiling::function]
    pub fn draw(&mut self, cx: &mut App) -> ArenaClearNeeded {
        let _arena_scope = ElementArenaScopeGuard::enter();
        #[cfg(feature = "frame-trace")]
        {
            self.frame_trace_logical_frame_id = crate::frame_trace::next_logical_frame_id();
            self.next_frame.scene.set_frame_trace_correlation(
                self.frame_trace_logical_frame_id,
                self.frame_trace_input_sequence_id,
                self.frame_trace_display_tick.get(),
            );
            // Тот же момент, что `LogicalFrameStarted` в Detailed: так CPU-время кадра
            // по `ReferenceTimed` и по Detailed считается от одной точки.
            if crate::frame_trace::is_reference_timing_enabled() {
                self.next_frame
                    .scene
                    .set_frame_trace_logical_frame_started_ns(
                        crate::frame_trace::monotonic_time_ns(),
                    );
            }
            record_frame_trace_scene_event(
                crate::frame_trace::FrameTraceEventKind::LogicalFrameStarted,
                &self.next_frame.scene,
            );
        }
        self.invalidate_entities();
        cx.entities.clear_accessed();
        debug_assert!(self.rendered_entity_stack.is_empty());
        self.invalidator.set_dirty(false);
        self.requested_autoscroll = None;

        // Возвращаем прежний input handler на его прежнее `None`-место, чтобы не сдвигать
        // сохранённые диапазоны `paint_range` для `reuse_paint`.
        if let Some(input_handler) = self.platform_window.take_input_handler() {
            if let Some(slot) = self
                .rendered_frame
                .input_handlers
                .iter_mut()
                .rev()
                .find(|handler| handler.is_none())
            {
                *slot = Some(input_handler);
            } else {
                self.rendered_frame.input_handlers.push(Some(input_handler));
            }
        }
        if !cx.mode.skip_drawing() {
            self.draw_roots(cx);
        }
        self.dirty_views.clear();
        self.next_frame.window_active = self.active.get();

        // Регистрируем активный input handler, не укорачивая вектор `input_handlers`.
        if let Some(input_handler) = self
            .next_frame
            .input_handlers
            .iter_mut()
            .rev()
            .find_map(Option::take)
        {
            self.platform_window.set_input_handler(input_handler);
        }

        self.layout_engine.as_mut().unwrap().clear();
        self.text_system().finish_frame();
        self.next_frame.finish(&mut self.rendered_frame);

        self.invalidator.set_phase(DrawPhase::Focus);
        let previous_focus_path = self.rendered_frame.focus_path();
        let previous_window_active = self.rendered_frame.window_active;
        mem::swap(&mut self.rendered_frame, &mut self.next_frame);
        self.next_frame.clear();
        #[cfg(feature = "testing-hooks")]
        {
            self.testing_frame_id = self.testing_frame_id.wrapping_add(1);
        }
        if self.should_build_accessibility_tree() {
            let viewport = self.viewport_size();
            let scale = self.scale_factor() as f64;
            if let Some(update) = self.accessibility.update(
                &self.rendered_frame.semantic_paint,
                self.rendered_frame.focus,
                accesskit::Rect::new(
                    0.,
                    0.,
                    f64::from(viewport.width.0),
                    f64::from(viewport.height.0),
                ),
                scale,
                self.title.as_deref().map(|title| title.as_ref()),
            ) {
                self.platform_window.update_accessibility(update);
            }
        }
        let current_focus_path = self.rendered_frame.focus_path();
        let current_window_active = self.rendered_frame.window_active;
        let mut focus_before_listeners = self.focus;

        if previous_focus_path != current_focus_path
            || previous_window_active != current_window_active
        {
            if !previous_focus_path.is_empty() && current_focus_path.is_empty() {
                self.focus_lost_path = previous_focus_path.clone();
                self.focus_lost_listeners
                    .clone()
                    .retain(&(), |listener| listener(self, cx));
                self.focus_lost_path = SmallVec::new();
                // Отслеживаем перенос фокуса только из `focus_listeners`, чтобы избежать
                // цикла при возврате на элемент вне дерева из `focus_lost_listeners`.
                focus_before_listeners = self.focus;
            }

            let event = WindowFocusEvent {
                previous_focus_path: if previous_window_active {
                    previous_focus_path
                } else {
                    Default::default()
                },
                current_focus_path: if current_window_active {
                    current_focus_path
                } else {
                    Default::default()
                },
            };
            self.focus_listeners
                .clone()
                .retain(&(), |listener| listener(&event, self, cx));
        }

        debug_assert!(self.rendered_entity_stack.is_empty());
        self.record_entities_accessed(cx);
        self.reset_cursor_style(cx);
        self.refreshing = false;
        self.invalidator.set_phase(DrawPhase::None);
        if self.focus != focus_before_listeners {
            self.refresh();
        }
        self.needs_present.set(true);

        #[cfg(feature = "frame-trace")]
        record_frame_trace_scene_event(
            crate::frame_trace::FrameTraceEventKind::LogicalFrameCompleted,
            &self.rendered_frame.scene,
        );

        ArenaClearNeeded
    }

    fn record_entities_accessed(&mut self, cx: &mut App) {
        let mut entities_ref = cx.entities.accessed_entities.borrow_mut();
        let mut entities = mem::take(entities_ref.deref_mut());
        drop(entities_ref);
        let handle = self.handle;
        cx.record_entities_accessed(
            handle,
            // Try moving window invalidator into the Window
            self.invalidator.clone(),
            &entities,
        );
        let mut entities_ref = cx.entities.accessed_entities.borrow_mut();
        mem::swap(&mut entities, entities_ref.deref_mut());
    }

    fn invalidate_entities(&mut self) {
        let mut views = self.invalidator.take_views();
        for entity in views.drain() {
            self.mark_view_dirty(entity);
        }
        self.invalidator.replace_views(views);
    }

    #[profiling::function]
    fn present(&mut self) {
        #[cfg(feature = "frame-trace")]
        {
            self.rendered_frame
                .scene
                .set_frame_trace_presentation_attempt(
                    crate::frame_trace::next_gpui_window_frame_id(),
                    self.frame_trace_display_tick.get(),
                );
            if self.rendered_frame.scene.take_frame_trace_diagnostic_hold() {
                let mut event = crate::frame_trace::FrameTraceEvent::now(
                    crate::frame_trace::FrameTraceEventKind::FrameSubmissionSkipped,
                );
                self.rendered_frame
                    .scene
                    .populate_frame_trace_event(&mut event);
                event.submission_skip_reason =
                    crate::frame_trace::FrameSubmissionSkipReason::DiagnosticHold as u64;
                crate::frame_trace::record(event);
                self.needs_present.set(true);
                profiling::finish_frame!();
                return;
            }
        }
        self.platform_window.draw(&self.rendered_frame.scene);
        self.needs_present.set(false);
        profiling::finish_frame!();
    }

    fn draw_roots(&mut self, cx: &mut App) {
        self.invalidator.set_phase(DrawPhase::Prepaint);
        #[cfg(feature = "frame-trace")]
        record_frame_trace_scene_event(
            crate::frame_trace::FrameTraceEventKind::WindowPrepaintStarted,
            &self.next_frame.scene,
        );
        self.tooltip_bounds.take();

        let _inspector_width: Pixels = rems(30.0).to_pixels(self.rem_size());
        let root_size = {
            #[cfg(any(feature = "inspector", debug_assertions))]
            {
                if self.inspector.is_some() {
                    let mut size = self.viewport_size;
                    size.width = (size.width - _inspector_width).max(px(0.0));
                    size
                } else {
                    self.viewport_size
                }
            }
            #[cfg(not(any(feature = "inspector", debug_assertions)))]
            {
                self.viewport_size
            }
        };

        // Layout all root elements. Like the root element on the web, auto-sized roots stretch
        // to fill the window viewport while explicit dimensions are preserved.
        let scale_factor = self.scale_factor();
        let mut root_element = self.root.as_ref().unwrap().clone().into_any();
        let root_layout_id = root_element.request_layout(self, cx);
        self.layout_engine
            .as_mut()
            .unwrap()
            .stretch_auto_size_to_fill(root_layout_id, root_size, scale_factor);
        root_element.prepaint_as_root(Point::default(), root_size.into(), self, cx);

        #[cfg(any(feature = "inspector", debug_assertions))]
        let inspector_element = self.prepaint_inspector(_inspector_width, cx);

        self.prepaint_deferred_draws(cx);
        let mut sorted_deferred_draws =
            (0..self.next_frame.deferred_draws.len()).collect::<SmallVec<[_; 8]>>();
        sorted_deferred_draws.sort_by_key(|ix| self.next_frame.deferred_draws[*ix].priority);

        let mut prompt_element = None;
        let mut active_drag_element = None;
        let mut tooltip_element = None;
        if let Some(prompt) = self.prompt.take() {
            let mut element = prompt.view.any_view().into_any();
            let prompt_layout_id = element.request_layout(self, cx);
            self.layout_engine
                .as_mut()
                .unwrap()
                .stretch_auto_size_to_fill(prompt_layout_id, root_size, scale_factor);
            element.prepaint_as_root(Point::default(), root_size.into(), self, cx);
            prompt_element = Some(element);
            self.prompt = Some(prompt);
        } else if let Some(active_drag) = cx.active_drag.take() {
            let mut element = active_drag.view.clone().into_any();
            let offset = self.mouse_position() - active_drag.cursor_offset;
            element.prepaint_as_root(offset, AvailableSpace::min_size(), self, cx);
            active_drag_element = Some(element);
            cx.active_drag = Some(active_drag);
        } else {
            tooltip_element = self.prepaint_tooltip(cx);
        }

        self.mouse_hit_test = self.next_frame.hit_test(self.mouse_position);

        // Now actually paint the elements.
        #[cfg(feature = "frame-trace")]
        record_frame_trace_scene_event(
            crate::frame_trace::FrameTraceEventKind::WindowPrepaintCompleted,
            &self.next_frame.scene,
        );
        self.invalidator.set_phase(DrawPhase::Paint);
        root_element.paint(self, cx);

        #[cfg(any(feature = "inspector", debug_assertions))]
        self.paint_inspector(inspector_element, cx);

        self.paint_deferred_draws(&sorted_deferred_draws, cx);

        if let Some(mut prompt_element) = prompt_element {
            prompt_element.paint(self, cx);
        } else if let Some(mut drag_element) = active_drag_element {
            drag_element.paint(self, cx);
        } else if let Some(mut tooltip_element) = tooltip_element {
            tooltip_element.paint(self, cx);
        }

        #[cfg(any(feature = "inspector", debug_assertions))]
        self.paint_inspector_hitbox(cx);

        #[cfg(feature = "frame-trace")]
        record_frame_trace_scene_event(
            crate::frame_trace::FrameTraceEventKind::WindowPaintCompleted,
            &self.next_frame.scene,
        );
    }

    fn prepaint_tooltip(&mut self, cx: &mut App) -> Option<AnyElement> {
        // Use indexing instead of iteration to avoid borrowing self for the duration of the loop.
        for tooltip_request_index in (0..self.next_frame.tooltip_requests.len()).rev() {
            let Some(Some(tooltip_request)) = self
                .next_frame
                .tooltip_requests
                .get(tooltip_request_index)
                .cloned()
            else {
                log::error!("Unexpectedly absent TooltipRequest");
                continue;
            };
            let mut element = tooltip_request.tooltip.view.clone().into_any();
            let mouse_position = tooltip_request.tooltip.mouse_position;
            let tooltip_size = element.layout_as_root(AvailableSpace::min_size(), self, cx);

            let mut tooltip_bounds =
                Bounds::new(mouse_position + point(px(1.), px(1.)), tooltip_size);
            let window_bounds = Bounds {
                origin: Point::default(),
                size: self.viewport_size(),
            };

            if tooltip_bounds.right() > window_bounds.right() {
                let new_x = mouse_position.x - tooltip_bounds.size.width - px(1.);
                if new_x >= Pixels::ZERO {
                    tooltip_bounds.origin.x = new_x;
                } else {
                    tooltip_bounds.origin.x = cmp::max(
                        Pixels::ZERO,
                        tooltip_bounds.origin.x - tooltip_bounds.right() - window_bounds.right(),
                    );
                }
            }

            if tooltip_bounds.bottom() > window_bounds.bottom() {
                let new_y = mouse_position.y - tooltip_bounds.size.height - px(1.);
                if new_y >= Pixels::ZERO {
                    tooltip_bounds.origin.y = new_y;
                } else {
                    tooltip_bounds.origin.y = cmp::max(
                        Pixels::ZERO,
                        tooltip_bounds.origin.y - tooltip_bounds.bottom() - window_bounds.bottom(),
                    );
                }
            }

            // It's possible for an element to have an active tooltip while not being painted (e.g.
            // via the `visible_on_hover` method). Since mouse listeners are not active in this
            // case, instead update the tooltip's visibility here.
            let is_visible =
                (tooltip_request.tooltip.check_visible_and_update)(tooltip_bounds, self, cx);
            if !is_visible {
                continue;
            }

            self.with_absolute_element_offset(tooltip_bounds.origin, |window| {
                element.prepaint(window, cx)
            });

            self.tooltip_bounds = Some(TooltipBounds {
                id: tooltip_request.id,
                bounds: tooltip_bounds,
            });
            return Some(element);
        }
        None
    }

    fn prepaint_deferred_draws(&mut self, cx: &mut App) {
        assert_eq!(self.element_id_stack.len(), 0);

        // Обрабатываем отложенную отрисовку раундами на месте без `mem::take`:
        // `prepaint_index` хранит индексы в `next_frame.deferred_draws`, поэтому вложенные
        // поповеры должны дописываться в тот же вектор без сдвига диапазонов `reuse_prepaint`.
        let mut round_start = 0;
        let mut depth = 0;
        loop {
            let round_end = self.next_frame.deferred_draws.len();
            if round_start == round_end {
                break;
            }
            assert!(depth < 10, "Exceeded maximum (10) deferred depth");
            depth += 1;

            let mut traversal_order = (round_start..round_end).collect::<SmallVec<[usize; 8]>>();
            traversal_order.sort_by_key(|ix| self.next_frame.deferred_draws[*ix].priority);

            for deferred_draw_ix in traversal_order {
                let (
                    element,
                    parent_node,
                    current_view,
                    absolute_offset,
                    content_mask,
                    priority,
                    prepaint_range,
                ) = {
                    let deferred_draw = &mut self.next_frame.deferred_draws[deferred_draw_ix];
                    self.element_id_stack
                        .clone_from(&deferred_draw.element_id_stack);
                    self.text_style_stack
                        .clone_from(&deferred_draw.text_style_stack);
                    (
                        deferred_draw.element.take(),
                        deferred_draw.parent_node,
                        deferred_draw.current_view,
                        deferred_draw.absolute_offset,
                        deferred_draw.content_mask,
                        deferred_draw.priority,
                        deferred_draw.prepaint_range.clone(),
                    )
                };
                self.next_frame.dispatch_tree.set_active_node(parent_node);
                cx.default_global::<DeferredPriorityStack>()
                    .0
                    .push(priority);

                let prepaint_start = self.prepaint_index();
                if let Some(mut element) = element {
                    self.with_rendered_view(current_view, |window| {
                        window.with_absolute_element_offset(absolute_offset, |window| {
                            window.with_content_mask(content_mask, |window| {
                                element.prepaint(window, cx)
                            })
                        });
                    });
                    self.next_frame.deferred_draws[deferred_draw_ix].element = Some(element);
                } else {
                    self.reuse_prepaint(prepaint_range);
                }
                let prepaint_end = self.prepaint_index();
                self.next_frame.deferred_draws[deferred_draw_ix].prepaint_range =
                    prepaint_start..prepaint_end;
                cx.default_global::<DeferredPriorityStack>().0.pop();
            }

            self.element_id_stack.clear();
            self.text_style_stack.clear();
            round_start = round_end;
        }
    }

    fn paint_deferred_draws(&mut self, deferred_draw_indices: &[usize], cx: &mut App) {
        assert_eq!(self.element_id_stack.len(), 0);

        let mut deferred_draws = mem::take(&mut self.next_frame.deferred_draws);
        for deferred_draw_ix in deferred_draw_indices {
            let mut deferred_draw = &mut deferred_draws[*deferred_draw_ix];
            self.element_id_stack
                .clone_from(&deferred_draw.element_id_stack);
            self.next_frame
                .dispatch_tree
                .set_active_node(deferred_draw.parent_node);

            let paint_start = self.paint_index();
            if let Some(element) = deferred_draw.element.as_mut() {
                let content_mask = deferred_draw.content_mask;
                self.with_rendered_view(deferred_draw.current_view, |window| {
                    window.with_content_mask(content_mask, |window| {
                        element.paint(window, cx);
                    });
                })
            } else {
                self.reuse_paint(deferred_draw.paint_range.clone());
            }
            let paint_end = self.paint_index();
            deferred_draw.paint_range = paint_start..paint_end;
        }
        self.next_frame.deferred_draws = deferred_draws;
        self.element_id_stack.clear();
    }

    pub(crate) fn prepaint_index(&self) -> PrepaintStateIndex {
        PrepaintStateIndex {
            hitboxes_index: self.next_frame.hitboxes.len(),
            tooltips_index: self.next_frame.tooltip_requests.len(),
            deferred_draws_index: self.next_frame.deferred_draws.len(),
            dispatch_tree_index: self.next_frame.dispatch_tree.len(),
            accessed_element_states_index: self.next_frame.accessed_element_states.len(),
            line_layout_index: self.text_system.layout_index(),
        }
    }

    pub(crate) fn reuse_prepaint(&mut self, range: Range<PrepaintStateIndex>) {
        self.next_frame.hitboxes.extend(
            self.rendered_frame.hitboxes[range.start.hitboxes_index..range.end.hitboxes_index]
                .iter()
                .cloned(),
        );
        self.next_frame.tooltip_requests.extend(
            self.rendered_frame.tooltip_requests
                [range.start.tooltips_index..range.end.tooltips_index]
                .iter_mut()
                .map(|request| request.take()),
        );
        self.next_frame.accessed_element_states.extend(
            self.rendered_frame.accessed_element_states[range.start.accessed_element_states_index
                ..range.end.accessed_element_states_index]
                .iter()
                .map(|(id, type_id)| (id.clone(), *type_id)),
        );
        self.text_system
            .reuse_layouts(range.start.line_layout_index..range.end.line_layout_index);

        let reused_subtree = self.next_frame.dispatch_tree.reuse_subtree(
            range.start.dispatch_tree_index..range.end.dispatch_tree_index,
            &mut self.rendered_frame.dispatch_tree,
            self.focus,
        );

        if reused_subtree.contains_focus() {
            self.next_frame.focus = self.focus;
        }

        self.next_frame.deferred_draws.extend(
            self.rendered_frame.deferred_draws
                [range.start.deferred_draws_index..range.end.deferred_draws_index]
                .iter()
                .map(|deferred_draw| DeferredDraw {
                    current_view: deferred_draw.current_view,
                    parent_node: reused_subtree.refresh_node_id(deferred_draw.parent_node),
                    element_id_stack: deferred_draw.element_id_stack.clone(),
                    text_style_stack: deferred_draw.text_style_stack.clone(),
                    priority: deferred_draw.priority,
                    content_mask: deferred_draw.content_mask,
                    element: None,
                    absolute_offset: deferred_draw.absolute_offset,
                    prepaint_range: deferred_draw.prepaint_range.clone(),
                    paint_range: deferred_draw.paint_range.clone(),
                }),
        );
    }

    pub(crate) fn paint_index(&self) -> PaintIndex {
        PaintIndex {
            scene_index: self.next_frame.scene.len(),
            mouse_listeners_index: self.next_frame.mouse_listeners.len(),
            input_handlers_index: self.next_frame.input_handlers.len(),
            cursor_styles_index: self.next_frame.cursor_styles.len(),
            accessed_element_states_index: self.next_frame.accessed_element_states.len(),
            tab_handle_index: self.next_frame.tab_stops.paint_index(),
            semantic_index: self.next_frame.semantic_paint.len(),
            line_layout_index: self.text_system.layout_index(),
            #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
            debug_bounds_index: self.next_frame.debug_bounds_log.len(),
            #[cfg(feature = "testing-hooks")]
            testing_debug_bounds_index: self.next_frame.testing_debug_bounds_log.len(),
            #[cfg(feature = "testing-hooks")]
            testing_hitbox_ids_index: self.next_frame.testing_hitbox_ids_log.len(),
            #[cfg(feature = "testing-hooks")]
            testing_node_hitboxes_index: self.next_frame.testing_node_hitboxes_log.len(),
            #[cfg(feature = "testing-hooks")]
            testing_focus_ids_index: self.next_frame.testing_focus_ids_log.len(),
            #[cfg(feature = "testing-hooks")]
            testing_active_animations_index: self.next_frame.testing_active_animations.len(),
        }
    }

    pub(crate) fn reuse_paint(&mut self, range: Range<PaintIndex>) {
        self.next_frame.semantic_paint.extend_from_slice(
            &self.rendered_frame.semantic_paint
                [range.start.semantic_index..range.end.semantic_index],
        );
        self.next_frame.cursor_styles.extend(
            self.rendered_frame.cursor_styles
                [range.start.cursor_styles_index..range.end.cursor_styles_index]
                .iter()
                .cloned(),
        );
        self.next_frame.input_handlers.extend(
            self.rendered_frame.input_handlers
                [range.start.input_handlers_index..range.end.input_handlers_index]
                .iter_mut()
                .map(|handler| handler.take()),
        );
        self.next_frame.mouse_listeners.extend(
            self.rendered_frame.mouse_listeners
                [range.start.mouse_listeners_index..range.end.mouse_listeners_index]
                .iter_mut()
                .map(|listener| listener.take()),
        );
        self.next_frame.accessed_element_states.extend(
            self.rendered_frame.accessed_element_states[range.start.accessed_element_states_index
                ..range.end.accessed_element_states_index]
                .iter()
                .map(|(id, type_id)| (id.clone(), *type_id)),
        );
        self.next_frame.tab_stops.replay(
            &self.rendered_frame.tab_stops.insertion_history
                [range.start.tab_handle_index..range.end.tab_handle_index],
        );

        #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
        for (selector, bounds) in &self.rendered_frame.debug_bounds_log
            [range.start.debug_bounds_index..range.end.debug_bounds_index]
        {
            self.next_frame
                .record_debug_bounds(selector.clone(), *bounds);
        }
        #[cfg(feature = "testing-hooks")]
        {
            for (selector, entry) in &self.rendered_frame.testing_debug_bounds_log
                [range.start.testing_debug_bounds_index..range.end.testing_debug_bounds_index]
            {
                self.next_frame
                    .record_testing_debug_bounds(selector.clone(), *entry);
            }
            for (hitbox_id, stable_id) in &self.rendered_frame.testing_hitbox_ids_log
                [range.start.testing_hitbox_ids_index..range.end.testing_hitbox_ids_index]
            {
                self.next_frame
                    .testing_hitbox_ids_log
                    .push((*hitbox_id, stable_id.clone()));
                self.next_frame
                    .testing_hitbox_ids
                    .insert(*hitbox_id, stable_id.clone());
            }
            for (stable_id, hitbox_id) in &self.rendered_frame.testing_node_hitboxes_log
                [range.start.testing_node_hitboxes_index..range.end.testing_node_hitboxes_index]
            {
                self.next_frame
                    .testing_node_hitboxes_log
                    .push((stable_id.clone(), *hitbox_id));
                self.next_frame
                    .testing_node_hitboxes
                    .insert(stable_id.clone(), *hitbox_id);
            }
            for (focus_id, stable_id) in &self.rendered_frame.testing_focus_ids_log
                [range.start.testing_focus_ids_index..range.end.testing_focus_ids_index]
            {
                self.next_frame
                    .record_testing_focus_id(*focus_id, stable_id.clone());
            }
            self.next_frame.testing_active_animations.extend_from_slice(
                &self.rendered_frame.testing_active_animations[range
                    .start
                    .testing_active_animations_index
                    ..range.end.testing_active_animations_index],
            );
        }

        self.text_system
            .reuse_layouts(range.start.line_layout_index..range.end.line_layout_index);
        self.next_frame.scene.replay(
            range.start.scene_index..range.end.scene_index,
            &self.rendered_frame.scene,
        );
    }

    /// Push a text style onto the stack, and call a function with that style active.
    /// Use [`Window::text_style`] to get the current, combined text style. This method
    /// should only be called as part of element drawing.
    // This function is called in a highly recursive manner in editor
    // prepainting, make sure its inlined to reduce the stack burden
    #[inline]
    pub fn with_text_style<F, R>(&mut self, style: Option<TextStyleRefinement>, f: F) -> R
    where
        F: FnOnce(&mut Self) -> R,
    {
        self.invalidator.debug_assert_paint_or_prepaint();
        if let Some(style) = style {
            self.text_style_stack.push(style);
            let result = f(self);
            self.text_style_stack.pop();
            result
        } else {
            f(self)
        }
    }

    /// Updates the cursor style at the platform level. This method should only be called
    /// during the paint phase of element drawing.
    pub fn set_cursor_style(&mut self, style: CursorStyle, hitbox: &Hitbox) {
        self.invalidator.debug_assert_paint();
        self.next_frame.cursor_styles.push(CursorStyleRequest {
            hitbox_id: Some(hitbox.id),
            style,
        });
    }

    /// Updates the cursor style for the entire window at the platform level. A cursor
    /// style using this method will have precedence over any cursor style set using
    /// `set_cursor_style`. This method should only be called during the paint
    /// phase of element drawing.
    pub fn set_window_cursor_style(&mut self, style: CursorStyle) {
        self.invalidator.debug_assert_paint();
        self.next_frame.cursor_styles.push(CursorStyleRequest {
            hitbox_id: None,
            style,
        })
    }

    /// Sets a tooltip to be rendered for the upcoming frame. This method should only be called
    /// during the paint phase of element drawing.
    pub fn set_tooltip(&mut self, tooltip: AnyTooltip) -> TooltipId {
        self.invalidator.debug_assert_prepaint();
        let id = TooltipId(post_inc(&mut self.next_tooltip_id.0));
        self.next_frame
            .tooltip_requests
            .push(Some(TooltipRequest { id, tooltip }));
        id
    }

    /// Invoke the given function with the given content mask after intersecting it
    /// with the current mask. This method should only be called during element drawing.
    // This function is called in a highly recursive manner in editor
    // prepainting, make sure its inlined to reduce the stack burden
    #[inline]
    pub fn with_content_mask<R>(
        &mut self,
        mask: Option<ContentMask<Pixels>>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.invalidator.debug_assert_paint_or_prepaint();
        if let Some(mask) = mask {
            let mask = mask.intersect(&self.content_mask());
            self.content_mask_stack.push(mask);
            let result = f(self);
            self.content_mask_stack.pop();
            result
        } else {
            f(self)
        }
    }

    /// Updates the global element offset relative to the current offset. This is used to implement
    /// scrolling. This method should only be called during the prepaint phase of element drawing.
    pub fn with_element_offset<R>(
        &mut self,
        offset: Point<Pixels>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.invalidator.debug_assert_prepaint();

        if offset.is_zero() {
            return f(self);
        };

        let abs_offset = self.element_offset() + offset;
        self.with_absolute_element_offset(abs_offset, f)
    }

    /// Updates the global element offset based on the given offset. This is used to implement
    /// drag handles and other manual painting of elements. This method should only be called during
    /// the prepaint phase of element drawing.
    pub fn with_absolute_element_offset<R>(
        &mut self,
        offset: Point<Pixels>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.invalidator.debug_assert_prepaint();
        self.element_offset_stack.push(offset);
        let result = f(self);
        self.element_offset_stack.pop();
        result
    }

    pub(crate) fn with_element_opacity<R>(
        &mut self,
        opacity: Option<f32>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.invalidator.debug_assert_paint_or_prepaint();

        let Some(opacity) = opacity else {
            return f(self);
        };
        let opacity = opacity.clamp(0.0, 1.0);
        if opacity >= 1.0 - f32::EPSILON {
            return f(self);
        }

        #[cfg(all(target_os = "macos", not(feature = "macos-blade")))]
        {
            let previous_opacity = self.element_opacity;
            let mark = self.next_frame.scene.push_opacity_layer();
            self.element_opacity = 1.0;
            let result = f(self);
            self.element_opacity = previous_opacity;
            self.next_frame.scene.finish_opacity_layer(
                mark,
                opacity,
                previous_opacity,
                Bounds::default(),
                Edges::default(),
            );
            result
        }

        #[cfg(not(all(target_os = "macos", not(feature = "macos-blade"))))]
        {
            let previous_opacity = self.element_opacity;
            self.element_opacity = previous_opacity * opacity;
            let result = f(self);
            self.element_opacity = previous_opacity;
            result
        }
    }

    /// Composites `f` with smooth alpha fade-out along the specified edges of `bounds`
    /// (analogous to CSS `mask-image: linear-gradient(...)`) multiplied by `alpha`.
    pub fn with_clip_fade<R>(
        &mut self,
        bounds: Bounds<Pixels>,
        fade_out: Edges<Pixels>,
        alpha: f32,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.invalidator.debug_assert_paint_or_prepaint();
        let alpha = alpha.clamp(0.0, 1.0);
        let has_fade = fade_out.top > px(0.)
            || fade_out.right > px(0.)
            || fade_out.bottom > px(0.)
            || fade_out.left > px(0.);
        if !has_fade && alpha >= 1.0 - f32::EPSILON {
            return f(self);
        }
        #[cfg(all(target_os = "macos", not(feature = "macos-blade")))]
        {
            let scale = self.scale_factor();
            let previous_opacity = self.element_opacity;
            let mark = self.next_frame.scene.push_opacity_layer();
            self.element_opacity = 1.0;
            let result = f(self);
            self.element_opacity = previous_opacity;
            let scaled_bounds = bounds.scale(scale);
            let scaled_fade = Edges {
                top: fade_out.top.scale(scale),
                right: fade_out.right.scale(scale),
                bottom: fade_out.bottom.scale(scale),
                left: fade_out.left.scale(scale),
            };
            self.next_frame.scene.finish_opacity_layer(
                mark,
                alpha,
                previous_opacity,
                scaled_bounds,
                scaled_fade,
            );
            result
        }
        #[cfg(not(all(target_os = "macos", not(feature = "macos-blade"))))]
        {
            let _ = (bounds, fade_out);
            self.with_element_opacity(Some(alpha), f)
        }
    }

    /// Snaps all four edges of `bounds` to whole device pixels so adjacent siblings share
    /// exact pixel seams without gaps or subpixel blur.
    pub fn snap_bounds_to_device_pixels(&self, bounds: Bounds<Pixels>) -> Bounds<Pixels> {
        let scale = self.scale_factor();
        let left = (bounds.origin.x.0 * scale).round() / scale;
        let top = (bounds.origin.y.0 * scale).round() / scale;
        let right = ((bounds.origin.x.0 + bounds.size.width.0) * scale).round() / scale;
        let bottom = ((bounds.origin.y.0 + bounds.size.height.0) * scale).round() / scale;
        Bounds {
            origin: point(px(left), px(top)),
            size: size(px((right - left).max(0.)), px((bottom - top).max(0.))),
        }
    }

    pub(crate) fn with_element_transform<R>(
        &mut self,
        transform: Option<TransformationMatrix>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.invalidator.debug_assert_paint_or_prepaint();

        let Some(transform) = transform else {
            return f(self);
        };

        let previous = self.element_transform;
        self.element_transform = previous.compose(transform);
        let result = f(self);
        self.element_transform = previous;
        result
    }

    /// Perform prepaint on child elements in a "retryable" manner, so that any side effects
    /// of prepaints can be discarded before prepainting again. This is used to support autoscroll
    /// where we need to prepaint children to detect the autoscroll bounds, then adjust the
    /// element offset and prepaint again. See [`crate::List`] for an example. This method should only be
    /// called during the prepaint phase of element drawing.
    pub fn transact<T, U>(&mut self, f: impl FnOnce(&mut Self) -> Result<T, U>) -> Result<T, U> {
        self.invalidator.debug_assert_prepaint();
        let index = self.prepaint_index();
        let result = f(self);
        if result.is_err() {
            self.next_frame.hitboxes.truncate(index.hitboxes_index);
            self.next_frame
                .tooltip_requests
                .truncate(index.tooltips_index);
            self.next_frame
                .deferred_draws
                .truncate(index.deferred_draws_index);
            self.next_frame
                .dispatch_tree
                .truncate(index.dispatch_tree_index);
            self.next_frame
                .accessed_element_states
                .truncate(index.accessed_element_states_index);
            self.text_system.truncate_layouts(index.line_layout_index);
        }
        result
    }

    /// When you call this method during [`Element::prepaint`], containing elements will attempt to
    /// scroll to cause the specified bounds to become visible. When they decide to autoscroll, they will call
    /// [`Element::prepaint`] again with a new set of bounds. See [`crate::List`] for an example of an element
    /// that supports this method being called on the elements it contains. This method should only be
    /// called during the prepaint phase of element drawing.
    pub fn request_autoscroll(&mut self, bounds: Bounds<Pixels>) {
        self.invalidator.debug_assert_prepaint();
        self.requested_autoscroll = Some(bounds);
    }

    /// This method can be called from a containing element such as [`crate::List`] to support the autoscroll behavior
    /// described in [`Self::request_autoscroll`].
    pub fn take_autoscroll(&mut self) -> Option<Bounds<Pixels>> {
        self.invalidator.debug_assert_prepaint();
        self.requested_autoscroll.take()
    }

    /// Asynchronously load an asset, if the asset hasn't finished loading this will return None.
    /// Your view will be re-drawn once the asset has finished loading.
    ///
    /// Note that the multiple calls to this method will only result in one `Asset::load` call at a
    /// time.
    pub fn use_asset<A: Asset>(&mut self, source: &A::Source, cx: &mut App) -> Option<A::Output> {
        let (task, is_first) = cx.fetch_asset::<A>(source);
        task.clone().now_or_never().or_else(|| {
            if is_first {
                let entity_id = self.current_view();
                self.spawn(cx, {
                    let task = task.clone();
                    async move |cx| {
                        task.await;

                        cx.on_next_frame(move |_, cx| {
                            cx.notify(entity_id);
                        });
                    }
                })
                .detach();
            }

            None
        })
    }

    /// Asynchronously load an asset, if the asset hasn't finished loading or doesn't exist this will return None.
    /// Your view will not be re-drawn once the asset has finished loading.
    ///
    /// Note that the multiple calls to this method will only result in one `Asset::load` call at a
    /// time.
    pub fn get_asset<A: Asset>(&mut self, source: &A::Source, cx: &mut App) -> Option<A::Output> {
        let (task, _) = cx.fetch_asset::<A>(source);
        task.now_or_never()
    }
    /// Obtain the current element offset. This method should only be called during the
    /// prepaint phase of element drawing.
    pub fn element_offset(&self) -> Point<Pixels> {
        self.invalidator.debug_assert_prepaint();
        self.element_offset_stack
            .last()
            .copied()
            .unwrap_or_default()
    }

    /// Obtain the current element opacity. This method should only be called during the
    /// prepaint phase of element drawing.
    #[inline]
    pub(crate) fn element_opacity(&self) -> f32 {
        self.invalidator.debug_assert_paint_or_prepaint();
        self.element_opacity
    }

    pub(crate) fn element_transform(&self) -> TransformationMatrix {
        self.invalidator.debug_assert_paint_or_prepaint();
        self.element_transform
    }

    /// Obtain the current content mask. This method should only be called during element drawing.
    pub fn content_mask(&self) -> ContentMask<Pixels> {
        self.invalidator.debug_assert_paint_or_prepaint();
        self.content_mask_stack
            .last()
            .cloned()
            .unwrap_or_else(|| ContentMask {
                bounds: Bounds {
                    origin: Point::default(),
                    size: self.viewport_size,
                },
            })
    }

    /// Provide elements in the called function with a new namespace in which their identifiers must be unique.
    /// This can be used within a custom element to distinguish multiple sets of child elements.
    pub fn with_element_namespace<R>(
        &mut self,
        element_id: impl Into<ElementId>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.element_id_stack.push(element_id.into());
        let result = f(self);
        self.element_id_stack.pop();
        result
    }

    /// Use a piece of state that exists as long this element is being rendered in consecutive frames.
    pub fn use_keyed_state<S: 'static>(
        &mut self,
        key: impl Into<ElementId>,
        cx: &mut App,
        init: impl FnOnce(&mut Self, &mut Context<S>) -> S,
    ) -> Entity<S> {
        let current_view = self.current_view();
        self.with_global_id(key.into(), |global_id, window| {
            window.with_element_state(global_id, |state: Option<Entity<S>>, window| {
                if let Some(state) = state {
                    (state.clone(), state)
                } else {
                    let new_state = cx.new(|cx| init(window, cx));
                    cx.observe(&new_state, move |_, cx| {
                        cx.notify(current_view);
                    })
                    .detach();
                    (new_state.clone(), new_state)
                }
            })
        })
    }

    /// Immediately push an element ID onto the stack. Useful for simplifying IDs in lists
    #[inline]
    pub fn with_id<R>(&mut self, id: impl Into<ElementId>, f: impl FnOnce(&mut Self) -> R) -> R {
        self.element_id_stack.push(id.into());
        let result = f(self);
        self.element_id_stack.pop();
        result
    }

    /// Use a piece of state that exists as long this element is being rendered in consecutive frames, without needing to specify a key
    ///
    /// NOTE: This method uses the location of the caller to generate an ID for this state.
    ///       If this is not sufficient to identify your state (e.g. you're rendering a list item),
    ///       you can provide a custom ElementID using the `use_keyed_state` method.
    #[track_caller]
    pub fn use_state<S: 'static>(
        &mut self,
        cx: &mut App,
        init: impl FnOnce(&mut Self, &mut Context<S>) -> S,
    ) -> Entity<S> {
        self.use_keyed_state(
            ElementId::CodeLocation(*core::panic::Location::caller()),
            cx,
            init,
        )
    }

    /// Updates or initializes state for an element with the given id that lives across multiple
    /// frames. If an element with this ID existed in the rendered frame, its state will be passed
    /// to the given closure. The state returned by the closure will be stored so it can be referenced
    /// when drawing the next frame. This method should only be called as part of element drawing.
    pub fn with_element_state<S, R>(
        &mut self,
        global_id: &GlobalElementId,
        f: impl FnOnce(Option<S>, &mut Self) -> (R, S),
    ) -> R
    where
        S: 'static,
    {
        self.invalidator.debug_assert_paint_or_prepaint();

        let key = (global_id.clone(), TypeId::of::<S>());
        self.next_frame.accessed_element_states.push(key.clone());

        if let Some(any) = self
            .next_frame
            .element_states
            .remove(&key)
            .or_else(|| self.rendered_frame.element_states.remove(&key))
        {
            let ElementStateBox {
                inner,
                #[cfg(debug_assertions)]
                type_name,
            } = any;
            // Using the extra inner option to avoid needing to reallocate a new box.
            let mut state_box = inner
                .downcast::<Option<S>>()
                .map_err(|_| {
                    #[cfg(debug_assertions)]
                    {
                        anyhow::anyhow!(
                            "invalid element state type for id, requested {:?}, actual: {:?}",
                            std::any::type_name::<S>(),
                            type_name
                        )
                    }

                    #[cfg(not(debug_assertions))]
                    {
                        anyhow::anyhow!(
                            "invalid element state type for id, requested {:?}",
                            std::any::type_name::<S>(),
                        )
                    }
                })
                .unwrap();

            let state = state_box.take().expect(
                "reentrant call to with_element_state for the same state type and element id",
            );
            let (result, state) = f(Some(state), self);
            state_box.replace(state);
            self.next_frame.element_states.insert(
                key,
                ElementStateBox {
                    inner: state_box,
                    #[cfg(debug_assertions)]
                    type_name,
                },
            );
            result
        } else {
            let (result, state) = f(None, self);
            self.next_frame.element_states.insert(
                key,
                ElementStateBox {
                    inner: Box::new(Some(state)),
                    #[cfg(debug_assertions)]
                    type_name: std::any::type_name::<S>(),
                },
            );
            result
        }
    }

    /// A variant of `with_element_state` that allows the element's id to be optional. This is a convenience
    /// method for elements where the element id may or may not be assigned. Prefer using `with_element_state`
    /// when the element is guaranteed to have an id.
    ///
    /// The first option means 'no ID provided'
    /// The second option means 'not yet initialized'
    pub fn with_optional_element_state<S, R>(
        &mut self,
        global_id: Option<&GlobalElementId>,
        f: impl FnOnce(Option<Option<S>>, &mut Self) -> (R, Option<S>),
    ) -> R
    where
        S: 'static,
    {
        self.invalidator.debug_assert_paint_or_prepaint();

        if let Some(global_id) = global_id {
            self.with_element_state(global_id, |state, cx| {
                let (result, state) = f(Some(state), cx);
                let state =
                    state.expect("you must return some state when you pass some element id");
                (result, state)
            })
        } else {
            let (result, state) = f(None, self);
            debug_assert!(
                state.is_none(),
                "you must not return an element state when passing None for the global id"
            );
            result
        }
    }

    /// Executes the given closure within the context of a tab group.
    #[inline]
    pub fn with_tab_group<R>(&mut self, index: Option<isize>, f: impl FnOnce(&mut Self) -> R) -> R {
        if let Some(index) = index {
            self.next_frame.tab_stops.begin_group(index);
            let result = f(self);
            self.next_frame.tab_stops.end_group();
            result
        } else {
            f(self)
        }
    }

    /// Defers the drawing of the given element, scheduling it to be painted on top of the currently-drawn tree
    /// at a later time. The `priority` parameter determines the drawing order relative to other deferred elements,
    /// with higher values being drawn on top.
    ///
    /// This method should only be called as part of the prepaint phase of element drawing.
    pub fn defer_draw(
        &mut self,
        element: AnyElement,
        absolute_offset: Point<Pixels>,
        priority: usize,
    ) {
        self.defer_draw_with_mask(element, absolute_offset, priority, None);
    }

    /// Defers the drawing of the given element with an optional [`ContentMask`] applied during
    /// both prepaint and paint.
    pub fn defer_draw_with_mask(
        &mut self,
        element: AnyElement,
        absolute_offset: Point<Pixels>,
        priority: usize,
        content_mask: Option<ContentMask<Pixels>>,
    ) {
        self.invalidator.debug_assert_prepaint();
        let parent_node = self.next_frame.dispatch_tree.active_node_id().unwrap();
        self.next_frame.deferred_draws.push(DeferredDraw {
            current_view: self.current_view(),
            parent_node,
            element_id_stack: self.element_id_stack.clone(),
            text_style_stack: self.text_style_stack.clone(),
            priority,
            element: Some(element),
            absolute_offset,
            content_mask,
            prepaint_range: PrepaintStateIndex::default()..PrepaintStateIndex::default(),
            paint_range: PaintIndex::default()..PaintIndex::default(),
        });
    }

    /// Creates a new painting layer for the specified bounds. A "layer" is a batch
    /// of geometry that are non-overlapping and have the same draw order. This is typically used
    /// for performance reasons.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn paint_layer<R>(&mut self, bounds: Bounds<Pixels>, f: impl FnOnce(&mut Self) -> R) -> R {
        self.invalidator.debug_assert_paint();

        let clipped_bounds = self.content_mask().visible_bounds(
            bounds,
            self.element_transform(),
            self.scale_factor(),
        );
        if !clipped_bounds.is_empty() {
            self.next_frame.scene.push_layer(clipped_bounds);
        }

        let result = f(self);

        if !clipped_bounds.is_empty() {
            self.next_frame.scene.pop_layer();
        }

        result
    }

    /// Paint one or more drop shadows into the scene for the next frame at the current z-index.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn paint_shadows(
        &mut self,
        bounds: Bounds<Pixels>,
        corner_radii: Corners<Pixels>,
        shadows: &[BoxShadow],
    ) {
        self.invalidator.debug_assert_paint();

        let scale_factor = self.scale_factor();
        let content_mask = self.content_mask();
        let opacity = self.element_opacity();
        let element_transform = self.element_transform();
        for shadow in shadows {
            let shadow_bounds = (bounds + shadow.offset).dilate(shadow.spread_radius);
            self.next_frame.scene.insert_primitive(Shadow {
                order: 0,
                blur_radius: shadow.blur_radius.scale(scale_factor),
                bounds: shadow_bounds.scale(scale_factor),
                content_mask: content_mask.scale(scale_factor),
                corner_radii: corner_radii.scale(scale_factor),
                color: shadow.color.opacity(opacity),
                transformation: element_transform,
            });
        }
    }

    fn largest_border_interior(quad: &Quad) -> Bounds<ScaledPixels> {
        let radii = &quad.corner_radii;
        let widths = &quad.border_widths;
        let edge_radii = Edges {
            top: radii.top_left.max(radii.top_right),
            right: radii.top_right.max(radii.bottom_right),
            bottom: radii.bottom_left.max(radii.bottom_right),
            left: radii.top_left.max(radii.bottom_left),
        };

        let antialias_inset = point(ScaledPixels(1.0), ScaledPixels(1.0));
        let inset_bounds = |top_left_inset, bottom_right_inset| {
            Bounds::from_corners(
                quad.bounds.origin + top_left_inset + antialias_inset,
                quad.bounds.bottom_right() - bottom_right_inset - antialias_inset,
            )
        };

        let horizontal_band = inset_bounds(
            point(widths.left, widths.top.max(edge_radii.top)),
            point(widths.right, widths.bottom.max(edge_radii.bottom)),
        );
        let vertical_band = inset_bounds(
            point(widths.left.max(edge_radii.left), widths.top),
            point(widths.right.max(edge_radii.right), widths.bottom),
        );

        let area = |bounds: &Bounds<ScaledPixels>| {
            bounds.size.width.0.max(0.) * bounds.size.height.0.max(0.)
        };
        if area(&horizontal_band) >= area(&vertical_band) {
            horizontal_band
        } else {
            vertical_band
        }
    }

    /// Paint one or more quads into the scene for the next frame at the current stacking context.
    /// Quads are colored rectangular regions with an optional background, border, and corner radius.
    /// see [`fill`], [`outline`], and [`quad`] to construct this type.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    ///
    /// Note that the `quad.corner_radii` are allowed to exceed the bounds, creating sharp corners
    /// where the circular arcs meet. This will not display well when combined with dashed borders.
    /// Use `Corners::clamp_radii_for_quad_size` if the radii should fit within the bounds.
    pub fn paint_quad(&mut self, quad: PaintQuad) {
        self.invalidator.debug_assert_paint();

        let scale_factor = self.scale_factor();
        let content_mask = self.content_mask();
        let opacity = self.element_opacity();
        let element_transform = self.element_transform();
        let is_unit_transform = element_transform == TransformationMatrix::unit();
        let scaled_bounds = if is_unit_transform {
            // Двухфазный device-pixel snapping: привязываем все 4 ребра к целым физическим
            // пикселям для чётких 1px-рамок и бесшовных стыков (отключается при `.scale()`/`.rotate()`).
            let raw = quad.bounds.scale(scale_factor);
            let left = raw.origin.x.0.round();
            let top = raw.origin.y.0.round();
            let right = (raw.origin.x.0 + raw.size.width.0).round();
            let bottom = (raw.origin.y.0 + raw.size.height.0).round();
            Bounds {
                origin: point(ScaledPixels(left), ScaledPixels(top)),
                size: size(
                    ScaledPixels((right - left).max(0.0)),
                    ScaledPixels((bottom - top).max(0.0)),
                ),
            }
        } else {
            quad.bounds.scale(scale_factor)
        };
        let scaled_borders = if is_unit_transform {
            let snap_border = |w: ScaledPixels| {
                if w.0 <= 0.0 {
                    ScaledPixels(0.0)
                } else {
                    ScaledPixels(w.0.round().max(1.0))
                }
            };
            let raw = quad.border_widths.scale(scale_factor);
            Edges {
                top: snap_border(raw.top),
                right: snap_border(raw.right),
                bottom: snap_border(raw.bottom),
                left: snap_border(raw.left),
            }
        } else {
            quad.border_widths.scale(scale_factor)
        };
        let quad = Quad {
            order: 0,
            bounds: scaled_bounds,
            content_mask: content_mask.scale(scale_factor),
            background: quad.background.opacity(opacity),
            border_color: quad.border_color.opacity(opacity),
            corner_radii: quad.corner_radii.scale(scale_factor),
            border_widths: scaled_borders,
            border_style: quad.border_style,
            transformation: element_transform,
        };

        // При неединичном преобразовании (`.rotate()` / `.scale()`) clip-полосы не
        // поворачиваются вместе с квадом, поэтому рисуем рамку одним примитивом.
        if !quad.background.is_transparent() || element_transform != TransformationMatrix::unit() {
            self.next_frame.scene.insert_primitive(quad);
            return;
        }

        let outer_bounds = quad.bounds;
        let inner_bounds = Self::largest_border_interior(&quad);

        if inner_bounds.is_empty() {
            self.next_frame.scene.insert_primitive(quad);
            return;
        }

        let strips = [
            // Top
            Bounds::from_corners(
                outer_bounds.origin,
                point(outer_bounds.right(), inner_bounds.top()),
            ),
            // Bottom
            Bounds::from_corners(
                point(outer_bounds.left(), inner_bounds.bottom()),
                outer_bounds.bottom_right(),
            ),
            // Left
            Bounds::from_corners(
                point(outer_bounds.left(), inner_bounds.top()),
                point(inner_bounds.left(), inner_bounds.bottom()),
            ),
            // Right
            Bounds::from_corners(
                point(inner_bounds.right(), inner_bounds.top()),
                point(outer_bounds.right(), inner_bounds.bottom()),
            ),
        ];

        for strip in strips {
            let content_mask_bounds = quad.content_mask.bounds.intersect(&strip);
            if !content_mask_bounds.is_empty() {
                self.next_frame.scene.insert_primitive(Quad {
                    content_mask: ContentMask {
                        bounds: content_mask_bounds,
                    },
                    ..quad
                });
            }
        }
    }

    /// Paint the given `Path` into the scene for the next frame at the current z-index.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn paint_path(&mut self, mut path: Path<Pixels>, color: impl Into<Background>) {
        self.invalidator.debug_assert_paint();

        let scale_factor = self.scale_factor();
        let content_mask = self.content_mask();
        let opacity = self.element_opacity();
        path.content_mask = content_mask;
        let color: Background = color.into();
        path.color = color.opacity(opacity);
        self.next_frame
            .scene
            .insert_primitive(path.scale(scale_factor));
    }

    /// Закрашивает треугольники `vertices` цветом `color` одним примитивом `Path` в текущем
    /// порядке отрисовки следующего кадра.
    ///
    /// Вершины идут тройками в `Pixels`. Результат совпадает с `paint_path` фигуры, в
    /// которую те же треугольники добавлены `push_triangle` с `st = (0, 1)` у всех вершин,
    /// но без промежуточной фигуры и её копии при масштабировании; границы — точный
    /// описывающий прямоугольник вершин. Пустой срез ничего не рисует.
    ///
    /// Вызывается только в фазе paint отрисовки элемента.
    pub fn paint_triangles(&mut self, vertices: &[Point<Pixels>], color: impl Into<Background>) {
        self.invalidator.debug_assert_paint();
        debug_assert_eq!(vertices.len() % 3, 0, "vertices must form whole triangles");

        let scale_factor = self.scale_factor();
        let content_mask = self.content_mask();
        let opacity = self.element_opacity();
        let color: Background = color.into();
        if let Some(path) = Path::<ScaledPixels>::filled_triangles(
            vertices,
            scale_factor,
            content_mask,
            color.opacity(opacity),
        ) {
            self.next_frame.scene.insert_primitive(path);
        }
    }

    /// Paint an underline into the scene for the next frame at the current z-index.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn paint_underline(
        &mut self,
        origin: Point<Pixels>,
        width: Pixels,
        style: &UnderlineStyle,
    ) {
        self.invalidator.debug_assert_paint();

        let scale_factor = self.scale_factor();
        let height = if style.wavy {
            style.thickness * 3.
        } else {
            style.thickness
        };
        let bounds = Bounds {
            origin,
            size: size(width, height),
        };
        let content_mask = self.content_mask();
        let element_opacity = self.element_opacity();

        self.next_frame.scene.insert_primitive(Underline {
            order: 0,
            pad: 0,
            bounds: bounds.scale(scale_factor),
            content_mask: content_mask.scale(scale_factor),
            color: style.color.unwrap_or_default().opacity(element_opacity),
            thickness: style.thickness.scale(scale_factor),
            wavy: if style.wavy { 1 } else { 0 },
        });
    }

    /// Paint a strikethrough into the scene for the next frame at the current z-index.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn paint_strikethrough(
        &mut self,
        origin: Point<Pixels>,
        width: Pixels,
        style: &StrikethroughStyle,
    ) {
        self.invalidator.debug_assert_paint();

        let scale_factor = self.scale_factor();
        let height = style.thickness;
        let bounds = Bounds {
            origin,
            size: size(width, height),
        };
        let content_mask = self.content_mask();
        let opacity = self.element_opacity();

        self.next_frame.scene.insert_primitive(Underline {
            order: 0,
            pad: 0,
            bounds: bounds.scale(scale_factor),
            content_mask: content_mask.scale(scale_factor),
            thickness: style.thickness.scale(scale_factor),
            color: style.color.unwrap_or_default().opacity(opacity),
            wavy: 0,
        });
    }

    /// Paints a monochrome (non-emoji) glyph into the scene for the next frame at the current z-index.
    ///
    /// The y component of the origin is the baseline of the glyph.
    /// You should generally prefer to use the [`ShapedLine::paint`](crate::ShapedLine::paint) or
    /// [`WrappedLine::paint`](crate::WrappedLine::paint) methods in the [`TextSystem`](crate::TextSystem).
    /// This method is only useful if you need to paint a single glyph that has already been shaped.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn paint_glyph(
        &mut self,
        origin: Point<Pixels>,
        font_id: FontId,
        glyph_id: GlyphId,
        font_size: Pixels,
        color: Hsla,
    ) -> Result<()> {
        self.invalidator.debug_assert_paint();

        let element_opacity = self.element_opacity();
        let scale_factor = self.scale_factor();
        let glyph_origin = origin.scale(scale_factor);

        let subpixel_variant = Point {
            x: (glyph_origin.x.0.fract() * SUBPIXEL_VARIANTS_X as f32).floor() as u8,
            y: (glyph_origin.y.0.fract() * SUBPIXEL_VARIANTS_Y as f32).floor() as u8,
        };
        let dilation = self.text_system().glyph_dilation_for_color(color);
        let params = RenderGlyphParams {
            font_id,
            glyph_id,
            font_size,
            subpixel_variant,
            scale_factor,
            is_emoji: false,
            dilation,
        };

        let raster_bounds = self.text_system().raster_bounds(&params)?;
        if !raster_bounds.is_zero() {
            let tile = self
                .sprite_atlas
                .get_or_insert_with(&params.clone().into(), &mut || {
                    let (size, bytes) = self.text_system().rasterize_glyph(&params)?;
                    Ok(Some((size, Cow::Owned(bytes))))
                })?
                .expect("Callback above only errors or returns Some");
            let bounds = Bounds {
                origin: glyph_origin.map(|px| px.floor()) + raster_bounds.origin.map(Into::into),
                size: tile.bounds.size.map(Into::into),
            };
            let content_mask = self.content_mask().scale(scale_factor);
            let element_transform = self.element_transform();
            self.next_frame.scene.insert_primitive(MonochromeSprite {
                order: 0,
                pad: 0,
                bounds,
                content_mask,
                color: color.opacity(element_opacity),
                tile,
                transformation: element_transform,
            });
        }
        Ok(())
    }

    /// Paints an emoji glyph into the scene for the next frame at the current z-index.
    ///
    /// The y component of the origin is the baseline of the glyph.
    /// You should generally prefer to use the [`ShapedLine::paint`](crate::ShapedLine::paint) or
    /// [`WrappedLine::paint`](crate::WrappedLine::paint) methods in the [`TextSystem`](crate::TextSystem).
    /// This method is only useful if you need to paint a single emoji that has already been shaped.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn paint_emoji(
        &mut self,
        origin: Point<Pixels>,
        font_id: FontId,
        glyph_id: GlyphId,
        font_size: Pixels,
    ) -> Result<()> {
        self.invalidator.debug_assert_paint();

        let scale_factor = self.scale_factor();
        let glyph_origin = origin.scale(scale_factor);
        let params = RenderGlyphParams {
            font_id,
            glyph_id,
            font_size,
            // We don't render emojis with subpixel variants.
            subpixel_variant: Default::default(),
            scale_factor,
            is_emoji: true,
            dilation: 0,
        };

        let raster_bounds = self.text_system().raster_bounds(&params)?;
        if !raster_bounds.is_zero() {
            let tile = self
                .sprite_atlas
                .get_or_insert_with(&params.clone().into(), &mut || {
                    let (size, bytes) = self.text_system().rasterize_glyph(&params)?;
                    Ok(Some((size, Cow::Owned(bytes))))
                })?
                .expect("Callback above only errors or returns Some");

            let bounds = Bounds {
                origin: glyph_origin.map(|px| px.floor()) + raster_bounds.origin.map(Into::into),
                size: tile.bounds.size.map(Into::into),
            };
            let content_mask = self.content_mask().scale(scale_factor);
            let opacity = self.element_opacity();

            let element_transform = self.element_transform();
            self.next_frame.scene.insert_primitive(PolychromeSprite {
                order: 0,
                pad: 0,
                grayscale: 0,
                texture_region: Bounds::new(point(0., 0.), size(1., 1.)),
                bounds,
                corner_radii: Default::default(),
                content_mask,
                tile,
                opacity,
                transformation: element_transform,
            });
        }
        Ok(())
    }

    /// Paint a monochrome SVG into the scene for the next frame at the current stacking context.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn paint_svg(
        &mut self,
        bounds: Bounds<Pixels>,
        path: SharedString,
        mut data: Option<&[u8]>,
        transformation: TransformationMatrix,
        color: Hsla,
        cx: &App,
    ) -> Result<()> {
        self.invalidator.debug_assert_paint();

        let element_opacity = self.element_opacity();
        let scale_factor = self.scale_factor();

        let bounds = bounds.scale(scale_factor);
        let params = RenderSvgParams {
            path,
            size: bounds.size.map(|pixels| {
                DevicePixels::from((pixels.0 * SMOOTH_SVG_SCALE_FACTOR).ceil() as i32)
            }),
        };

        let Some(tile) =
            self.sprite_atlas
                .get_or_insert_with(&params.clone().into(), &mut || {
                    let Some((size, bytes)) = cx.svg_renderer.render_alpha_mask(&params, data)?
                    else {
                        return Ok(None);
                    };
                    Ok(Some((size, Cow::Owned(bytes))))
                })?
        else {
            return Ok(());
        };
        let content_mask = self.content_mask().scale(scale_factor);
        let svg_bounds = Bounds {
            origin: bounds.center()
                - Point::new(
                    ScaledPixels(tile.bounds.size.width.0 as f32 / SMOOTH_SVG_SCALE_FACTOR / 2.),
                    ScaledPixels(tile.bounds.size.height.0 as f32 / SMOOTH_SVG_SCALE_FACTOR / 2.),
                ),
            size: tile
                .bounds
                .size
                .map(|value| ScaledPixels(value.0 as f32 / SMOOTH_SVG_SCALE_FACTOR)),
        };

        let element_transform = self.element_transform();
        self.next_frame.scene.insert_primitive(MonochromeSprite {
            order: 0,
            pad: 0,
            bounds: svg_bounds
                .map_origin(|origin| origin.round())
                .map_size(|size| size.ceil()),
            content_mask,
            color: color.opacity(element_opacity),
            tile,
            transformation: element_transform.compose(transformation),
        });

        Ok(())
    }

    /// Paint an image into the scene for the next frame at the current z-index.
    /// This method will panic if the frame_index is not valid
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn paint_image(
        &mut self,
        bounds: Bounds<Pixels>,
        corner_radii: Corners<Pixels>,
        data: Arc<RenderImage>,
        frame_index: usize,
        grayscale: bool,
    ) -> Result<()> {
        self.paint_image_in_frame(bounds, bounds, corner_radii, data, frame_index, grayscale)
    }

    pub(crate) fn paint_image_in_frame(
        &mut self,
        frame: Bounds<Pixels>,
        raster: Bounds<Pixels>,
        corner_radii: Corners<Pixels>,
        data: Arc<RenderImage>,
        frame_index: usize,
        grayscale: bool,
    ) -> Result<()> {
        self.invalidator.debug_assert_paint();
        let Some((visible, texture_region)) = image_region(frame, raster) else {
            return Ok(());
        };
        let scale_factor = self.scale_factor();
        let bounds = visible.scale(scale_factor);
        let params = RenderImageParams {
            image_id: data.id,
            frame_index,
        };

        let tile = self
            .sprite_atlas
            .get_or_insert_with(&params.into(), &mut || {
                Ok(Some((
                    data.size(frame_index),
                    Cow::Borrowed(
                        data.as_bytes(frame_index)
                            .expect("It's the caller's job to pass a valid frame index"),
                    ),
                )))
            })?
            .expect("Callback above only returns Some");
        let content_mask = self.content_mask().scale(scale_factor);
        let corner_radii = corner_radii.scale(scale_factor);
        let opacity = self.element_opacity();

        let element_transform = self.element_transform();
        self.next_frame.scene.insert_primitive(PolychromeSprite {
            order: 0,
            pad: 0,
            grayscale: u32::from(grayscale),
            texture_region,
            bounds: bounds
                .map_origin(|origin| origin.floor())
                .map_size(|size| size.ceil()),
            content_mask,
            corner_radii,
            tile,
            opacity,
            transformation: element_transform,
        });
        Ok(())
    }

    /// Paint a surface into the scene for the next frame at the current z-index.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    #[cfg(target_os = "macos")]
    pub fn paint_surface(
        &mut self,
        bounds: Bounds<Pixels>,
        image_buffer: CFRetained<CVPixelBuffer>,
    ) {
        use crate::PaintSurface;

        self.invalidator.debug_assert_paint();

        let scale_factor = self.scale_factor();
        let bounds = bounds.scale(scale_factor);
        let content_mask = self.content_mask().scale(scale_factor);
        self.next_frame.scene.insert_primitive(PaintSurface {
            order: 0,
            bounds,
            content_mask,
            image_buffer,
        });
    }

    /// Removes an image from the sprite atlas.
    pub fn drop_image(&mut self, data: Arc<RenderImage>) -> Result<()> {
        for frame_index in 0..data.frame_count() {
            let params = RenderImageParams {
                image_id: data.id,
                frame_index,
            };

            self.sprite_atlas.remove(&params.clone().into());
        }

        Ok(())
    }

    /// Add a node to the layout tree for the current frame. Takes the `Style` of the element for which
    /// layout is being requested, along with the layout ids of any children. This method is called during
    /// calls to the [`Element::request_layout`] trait method and enables any element to participate in layout.
    ///
    /// This method should only be called as part of the request_layout or prepaint phase of element drawing.
    #[must_use]
    pub fn request_layout(
        &mut self,
        style: Style,
        children: impl IntoIterator<Item = LayoutId>,
        cx: &mut App,
    ) -> LayoutId {
        self.invalidator.debug_assert_prepaint();

        cx.layout_id_buffer.clear();
        cx.layout_id_buffer.extend(children);
        let rem_size = self.rem_size();
        let scale_factor = self.scale_factor();

        self.layout_engine.as_mut().unwrap().request_layout(
            style,
            rem_size,
            scale_factor,
            &cx.layout_id_buffer,
        )
    }

    /// Add a node to the layout tree for the current frame. Instead of taking a `Style` and children,
    /// this variant takes a function that is invoked during layout so you can use arbitrary logic to
    /// determine the element's size. One place this is used internally is when measuring text.
    ///
    /// The given closure is invoked at layout time with the known dimensions and available space and
    /// returns a `Size`.
    ///
    /// This method should only be called as part of the request_layout or prepaint phase of element drawing.
    pub fn request_measured_layout<F>(&mut self, style: Style, measure: F) -> LayoutId
    where
        F: Fn(Size<Option<Pixels>>, Size<AvailableSpace>, &mut Window, &mut App) -> Size<Pixels>
            + 'static,
    {
        self.invalidator.debug_assert_prepaint();

        let rem_size = self.rem_size();
        let scale_factor = self.scale_factor();
        self.layout_engine
            .as_mut()
            .unwrap()
            .request_measured_layout(style, rem_size, scale_factor, measure)
    }

    /// Compute the layout for the given id within the given available space.
    /// This method is called for its side effect, typically by the framework prior to painting.
    /// After calling it, you can request the bounds of the given layout node id or any descendant.
    ///
    /// This method should only be called as part of the prepaint phase of element drawing.
    pub fn compute_layout(
        &mut self,
        layout_id: LayoutId,
        available_space: Size<AvailableSpace>,
        cx: &mut App,
    ) {
        self.invalidator.debug_assert_prepaint();

        let mut layout_engine = self.layout_engine.take().unwrap();
        layout_engine.compute_layout(layout_id, available_space, self, cx);
        self.layout_engine = Some(layout_engine);
    }

    /// Obtain the bounds computed for the given LayoutId relative to the window. This method will usually be invoked by
    /// GPUI itself automatically in order to pass your element its `Bounds` automatically.
    ///
    /// This method should only be called as part of element drawing.
    pub fn layout_bounds(&mut self, layout_id: LayoutId) -> Bounds<Pixels> {
        self.invalidator.debug_assert_prepaint();

        let scale_factor = self.scale_factor();
        let mut bounds = self
            .layout_engine
            .as_mut()
            .unwrap()
            .layout_bounds(layout_id, scale_factor)
            .map(Into::into);
        bounds.origin += self.element_offset();
        bounds
    }

    /// This method should be called during `prepaint`. You can use
    /// the returned [Hitbox] during `paint` or in an event handler
    /// to determine whether the inserted hitbox was the topmost.
    ///
    /// This method should only be called as part of the prepaint phase of element drawing.
    pub fn insert_hitbox(&mut self, bounds: Bounds<Pixels>, behavior: HitboxBehavior) -> Hitbox {
        self.invalidator.debug_assert_prepaint();

        let content_mask = self.content_mask();
        let mut id = self.next_hitbox_id;
        self.next_hitbox_id = self.next_hitbox_id.next();
        let hitbox = Hitbox {
            id,
            bounds,
            content_mask,
            behavior,
        };
        self.next_frame.hitboxes.push(hitbox.clone());
        hitbox
    }

    /// Set a hitbox which will act as a control area of the platform window.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn insert_window_control_hitbox(&mut self, area: WindowControlArea, hitbox: Hitbox) {
        self.invalidator.debug_assert_paint();
        self.next_frame.window_control_hitboxes.push((area, hitbox));
    }

    /// Sets the key context for the current element. This context will be used to translate
    /// keybindings into actions.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn set_key_context(&mut self, context: KeyContext) {
        self.invalidator.debug_assert_paint();
        self.next_frame.dispatch_tree.set_key_context(context);
    }

    /// Sets the focus handle for the current element. This handle will be used to manage focus state
    /// and keyboard event dispatch for the element.
    ///
    /// This method should only be called as part of the prepaint phase of element drawing.
    pub fn set_focus_handle(&mut self, focus_handle: &FocusHandle, _: &App) {
        self.invalidator.debug_assert_prepaint();
        if focus_handle.is_focused(self) {
            self.next_frame.focus = Some(focus_handle.id);
        }
        self.next_frame.dispatch_tree.set_focus_id(focus_handle.id);
    }

    /// Sets the view id for the current element, which will be used to manage view caching.
    ///
    /// This method should only be called as part of element prepaint. We plan on removing this
    /// method eventually when we solve some issues that require us to construct editor elements
    /// directly instead of always using editors via views.
    pub fn set_view_id(&mut self, view_id: EntityId) {
        self.invalidator.debug_assert_prepaint();
        self.next_frame.dispatch_tree.set_view_id(view_id);
    }

    /// Get the entity ID for the currently rendering view
    pub fn current_view(&self) -> EntityId {
        self.invalidator.debug_assert_paint_or_prepaint();
        self.rendered_entity_stack.last().copied().unwrap()
    }

    pub(crate) fn with_rendered_view<R>(
        &mut self,
        id: EntityId,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.rendered_entity_stack.push(id);
        let result = f(self);
        self.rendered_entity_stack.pop();
        result
    }

    /// Executes the provided function with the specified image cache.
    pub fn with_image_cache<F, R>(&mut self, image_cache: Option<AnyImageCache>, f: F) -> R
    where
        F: FnOnce(&mut Self) -> R,
    {
        if let Some(image_cache) = image_cache {
            self.image_cache_stack.push(image_cache);
            let result = f(self);
            self.image_cache_stack.pop();
            result
        } else {
            f(self)
        }
    }

    /// Sets an input handler, such as [`ElementInputHandler`][element_input_handler], which interfaces with the
    /// platform to receive textual input with proper integration with concerns such
    /// as IME interactions. This handler will be active for the upcoming frame until the following frame is
    /// rendered.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    ///
    /// [element_input_handler]: crate::ElementInputHandler
    pub fn handle_input(
        &mut self,
        focus_handle: &FocusHandle,
        input_handler: impl InputHandler,
        cx: &App,
    ) {
        self.invalidator.debug_assert_paint();

        if focus_handle.is_focused(self) {
            let cx = self.to_async(cx);
            self.next_frame
                .input_handlers
                .push(Some(PlatformInputHandler::new(cx, Box::new(input_handler))));
        }
    }

    /// Register a mouse event listener on the window for the next frame. The type of event
    /// is determined by the first parameter of the given listener. When the next frame is rendered
    /// the listener will be cleared.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn on_mouse_event<Event: MouseEvent>(
        &mut self,
        mut listener: impl FnMut(&Event, DispatchPhase, &mut Window, &mut App) + 'static,
    ) {
        self.invalidator.debug_assert_paint();

        self.next_frame.mouse_listeners.push(Some(Box::new(
            move |event: &dyn Any, phase: DispatchPhase, window: &mut Window, cx: &mut App| {
                if let Some(event) = event.downcast_ref() {
                    listener(event, phase, window, cx)
                }
            },
        )));
    }

    /// Register a key event listener on this node for the next frame. The type of event
    /// is determined by the first parameter of the given listener. When the next frame is rendered
    /// the listener will be cleared.
    ///
    /// This is a fairly low-level method, so prefer using event handlers on elements unless you have
    /// a specific need to register a listener yourself.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn on_key_event<Event: KeyEvent>(
        &mut self,
        listener: impl Fn(&Event, DispatchPhase, &mut Window, &mut App) + 'static,
    ) {
        self.invalidator.debug_assert_paint();

        self.next_frame.dispatch_tree.on_key_event(Rc::new(
            move |event: &dyn Any, phase, window: &mut Window, cx: &mut App| {
                if let Some(event) = event.downcast_ref::<Event>() {
                    listener(event, phase, window, cx)
                }
            },
        ));
    }

    /// Register a modifiers changed event listener on the window for the next frame.
    ///
    /// This is a fairly low-level method, so prefer using event handlers on elements unless you have
    /// a specific need to register a global listener.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn on_modifiers_changed(
        &mut self,
        listener: impl Fn(&ModifiersChangedEvent, &mut Window, &mut App) + 'static,
    ) {
        self.invalidator.debug_assert_paint();

        self.next_frame.dispatch_tree.on_modifiers_changed(Rc::new(
            move |event: &ModifiersChangedEvent, window: &mut Window, cx: &mut App| {
                listener(event, window, cx)
            },
        ));
    }

    /// Register a listener to be called when the given focus handle or one of its descendants receives focus.
    /// This does not fire if the given focus handle - or one of its descendants - was previously focused.
    /// Returns a subscription and persists until the subscription is dropped.
    pub fn on_focus_in(
        &mut self,
        handle: &FocusHandle,
        cx: &mut App,
        mut listener: impl FnMut(&mut Window, &mut App) + 'static,
    ) -> Subscription {
        let focus_id = handle.id;
        let (subscription, activate) =
            self.new_focus_listener(Box::new(move |event, window, cx| {
                if event.is_focus_in(focus_id) {
                    listener(window, cx);
                }
                true
            }));
        cx.defer(move |_| activate());
        subscription
    }

    /// Register a listener to be called when the given focus handle or one of its descendants loses focus.
    /// Returns a subscription and persists until the subscription is dropped.
    pub fn on_focus_out(
        &mut self,
        handle: &FocusHandle,
        cx: &mut App,
        mut listener: impl FnMut(FocusOutEvent, &mut Window, &mut App) + 'static,
    ) -> Subscription {
        let focus_id = handle.id;
        let (subscription, activate) =
            self.new_focus_listener(Box::new(move |event, window, cx| {
                if let Some(blurred_id) = event.previous_focus_path.last().copied()
                    && event.is_focus_out(focus_id)
                {
                    let event = FocusOutEvent {
                        blurred: WeakFocusHandle {
                            id: blurred_id,
                            handles: Arc::downgrade(&cx.focus_handles),
                        },
                    };
                    listener(event, window, cx)
                }
                true
            }));
        cx.defer(move |_| activate());
        subscription
    }

    fn reset_cursor_style(&self, cx: &mut App) {
        // Set the cursor only if we're the active window.
        if self.is_window_hovered() {
            let style = self
                .rendered_frame
                .cursor_style(self)
                .unwrap_or(CursorStyle::Arrow);
            cx.platform.set_cursor_style(style);
        }
    }

    /// Dispatch a given keystroke as though the user had typed it.
    /// You can create a keystroke with Keystroke::parse("").
    pub fn dispatch_keystroke(&mut self, keystroke: Keystroke, cx: &mut App) -> bool {
        let keystroke = keystroke.with_simulated_ime();
        let result = self.dispatch_event(
            PlatformInput::KeyDown(KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: false,
                prefer_character_input: false,
            }),
            cx,
        );
        if !result.propagate {
            return true;
        }

        if let Some(input) = keystroke.key_char
            && let Some(mut input_handler) = self.platform_window.take_input_handler()
        {
            input_handler.dispatch_input(&input, self, cx);
            self.platform_window.set_input_handler(input_handler);
            return true;
        }

        false
    }

    /// Return a key binding string for an action, to display in the UI. Uses the highest precedence
    /// binding for the action (last binding added to the keymap).
    pub fn keystroke_text_for(&self, action: &dyn Action) -> String {
        self.highest_precedence_binding_for_action(action)
            .map(|binding| {
                binding
                    .keystrokes()
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_else(|| action.name().to_string())
    }

    /// Dispatch a mouse or keyboard event on the window.
    #[profiling::function]
    pub fn dispatch_event(&mut self, event: PlatformInput, cx: &mut App) -> DispatchEventResult {
        self.last_input_timestamp.set(Instant::now());

        // Track input modality for focus-visible styling and hover suppression.
        let old_modality = self.last_input_modality;
        self.last_input_modality = match &event {
            PlatformInput::KeyDown(_) => InputModality::Keyboard,
            PlatformInput::MouseMove(_)
            | PlatformInput::MouseDown(_)
            | PlatformInput::MouseUp(_)
            | PlatformInput::MousePressure(_)
            | PlatformInput::ScrollWheel(_)
            | PlatformInput::Magnify(_)
            | PlatformInput::Rotate(_)
            | PlatformInput::FileDrop(_) => InputModality::Mouse,
            _ => self.last_input_modality,
        };
        if self.last_input_modality != old_modality {
            self.refresh();
        }

        // Handlers may set this to false by calling `stop_propagation`.
        cx.propagate_event = true;
        // Handlers may set this to true by calling `prevent_default`.
        self.default_prevented = false;

        let event = match event {
            // Track the mouse position with our own state, since accessing the platform
            // API for the mouse position can only occur on the main thread.
            PlatformInput::MouseMove(mouse_move) => {
                self.mouse_position = mouse_move.position;
                self.modifiers = mouse_move.modifiers;
                PlatformInput::MouseMove(mouse_move)
            }
            PlatformInput::MouseDown(mouse_down) => {
                self.mouse_position = mouse_down.position;
                self.modifiers = mouse_down.modifiers;
                PlatformInput::MouseDown(mouse_down)
            }
            PlatformInput::MouseUp(mouse_up) => {
                self.mouse_position = mouse_up.position;
                self.modifiers = mouse_up.modifiers;
                PlatformInput::MouseUp(mouse_up)
            }
            PlatformInput::MousePressure(mouse_pressure) => {
                self.mouse_position = mouse_pressure.position;
                self.modifiers = mouse_pressure.modifiers;
                PlatformInput::MousePressure(mouse_pressure)
            }
            PlatformInput::MouseExited(mouse_exited) => {
                self.modifiers = mouse_exited.modifiers;
                PlatformInput::MouseExited(mouse_exited)
            }
            PlatformInput::ModifiersChanged(modifiers_changed) => {
                self.modifiers = modifiers_changed.modifiers;
                self.capslock = modifiers_changed.capslock;
                PlatformInput::ModifiersChanged(modifiers_changed)
            }
            PlatformInput::ScrollWheel(scroll_wheel) => {
                self.mouse_position = scroll_wheel.position;
                self.modifiers = scroll_wheel.modifiers;
                PlatformInput::ScrollWheel(scroll_wheel)
            }
            PlatformInput::Magnify(magnify) => {
                self.mouse_position = magnify.position;
                self.modifiers = magnify.modifiers;
                PlatformInput::Magnify(magnify)
            }
            PlatformInput::Rotate(rotate) => {
                self.mouse_position = rotate.position;
                self.modifiers = rotate.modifiers;
                PlatformInput::Rotate(rotate)
            }
            // Translate dragging and dropping of external files from the operating system
            // to internal drag and drop events.
            PlatformInput::FileDrop(file_drop) => match file_drop {
                FileDropEvent::Entered { position, paths } => {
                    self.mouse_position = position;
                    if cx.active_drag.is_none() {
                        cx.active_drag = Some(AnyDrag {
                            value: Arc::new(paths.clone()),
                            view: cx.new(|_| paths).into(),
                            cursor_offset: position,
                            cursor_style: None,
                        });
                    }
                    PlatformInput::MouseMove(MouseMoveEvent {
                        position,
                        pressed_button: Some(MouseButton::Left),
                        modifiers: Modifiers::default(),
                    })
                }
                FileDropEvent::Pending { position } => {
                    self.mouse_position = position;
                    PlatformInput::MouseMove(MouseMoveEvent {
                        position,
                        pressed_button: Some(MouseButton::Left),
                        modifiers: Modifiers::default(),
                    })
                }
                FileDropEvent::Submit { position } => {
                    cx.activate(true);
                    self.mouse_position = position;
                    PlatformInput::MouseUp(MouseUpEvent {
                        button: MouseButton::Left,
                        position,
                        modifiers: Modifiers::default(),
                        click_count: 1,
                    })
                }
                FileDropEvent::Exited => {
                    cx.active_drag.take();
                    self.refresh();
                    PlatformInput::FileDrop(FileDropEvent::Exited)
                }
            },
            PlatformInput::KeyDown(_) | PlatformInput::KeyUp(_) => event,
        };

        if let Some(any_mouse_event) = event.mouse_event() {
            self.dispatch_mouse_event(any_mouse_event, cx);
        } else if let Some(any_key_event) = event.keyboard_event() {
            self.dispatch_key_event(any_key_event, cx);
        }

        DispatchEventResult {
            propagate: cx.propagate_event,
            default_prevented: self.default_prevented,
        }
    }

    fn dispatch_mouse_event(&mut self, event: &dyn Any, cx: &mut App) {
        let hit_test = self.rendered_frame.hit_test(self.mouse_position());
        if hit_test != self.mouse_hit_test {
            self.mouse_hit_test = hit_test;
            self.reset_cursor_style(cx);
        }

        #[cfg(any(feature = "inspector", debug_assertions))]
        if self.is_inspector_picking(cx) {
            self.handle_inspector_mouse_event(event, cx);
            // When inspector is picking, all other mouse handling is skipped.
            return;
        }

        let mut mouse_listeners = mem::take(&mut self.rendered_frame.mouse_listeners);

        // Capture phase, events bubble from back to front. Handlers for this phase are used for
        // special purposes, such as detecting events outside of a given Bounds.
        for listener in &mut mouse_listeners {
            let listener = listener.as_mut().unwrap();
            listener(event, DispatchPhase::Capture, self, cx);
            if !cx.propagate_event {
                break;
            }
        }

        // Bubble phase, where most normal handlers do their work.
        if cx.propagate_event {
            for listener in mouse_listeners.iter_mut().rev() {
                let listener = listener.as_mut().unwrap();
                listener(event, DispatchPhase::Bubble, self, cx);
                if !cx.propagate_event {
                    break;
                }
            }
        }

        self.rendered_frame.mouse_listeners = mouse_listeners;

        if event.is::<MouseUpEvent>() && self.captured_hitbox.is_some() {
            self.captured_hitbox = None;
        }

        if cx.has_active_drag() {
            if event.is::<MouseMoveEvent>() {
                // If this was a mouse move event, redraw the window so that the
                // active drag can follow the mouse cursor.
                self.refresh();
            } else if event.is::<MouseUpEvent>() {
                // If this was a mouse up event, cancel the active drag and notify cancel handlers.
                cx.stop_active_drag(self);
            }
        }
    }

    fn dispatch_key_event(&mut self, event: &dyn Any, cx: &mut App) {
        if self.invalidator.is_dirty() {
            self.draw(cx).clear();
        }

        // Нажатие `Escape` во время активного перетаскивания отменяет drag-сессию
        // и вызывает `on_drag_cancel` без ручного перехвата в каждом компоненте.
        if let Some(key_down) = event.downcast_ref::<KeyDownEvent>()
            && key_down.keystroke.key == "escape"
            && !key_down.keystroke.modifiers.modified()
            && cx.has_active_drag()
        {
            cx.stop_active_drag(self);
            return;
        }

        let node_id = self.focus_node_id_in_rendered_frame(self.focus);
        let dispatch_path = self.rendered_frame.dispatch_tree.dispatch_path(node_id);

        let mut keystroke: Option<Keystroke> = None;

        if let Some(event) = event.downcast_ref::<ModifiersChangedEvent>() {
            if event.modifiers.number_of_modifiers() == 0
                && self.pending_modifier.modifiers.number_of_modifiers() == 1
                && !self.pending_modifier.saw_other_input
            {
                let key = match self.pending_modifier.modifiers {
                    modifiers if modifiers.shift => Some("shift"),
                    modifiers if modifiers.control => Some("control"),
                    modifiers if modifiers.alt => Some("alt"),
                    modifiers if modifiers.platform => Some("platform"),
                    modifiers if modifiers.function => Some("function"),
                    _ => None,
                };
                if let Some(key) = key {
                    keystroke = Some(Keystroke {
                        key: key.to_string(),
                        key_char: None,
                        modifiers: Modifiers::default(),
                    });
                }
            }

            if self.pending_modifier.modifiers.number_of_modifiers() == 0
                && event.modifiers.number_of_modifiers() == 1
            {
                self.pending_modifier.saw_other_input = false
            } else if event.modifiers.number_of_modifiers() > 1 {
                self.pending_modifier.saw_other_input = true
            }
            self.pending_modifier.modifiers = event.modifiers
        } else if let Some(key_down_event) = event.downcast_ref::<KeyDownEvent>() {
            self.pending_modifier.saw_other_input = true;
            keystroke = Some(key_down_event.keystroke.clone());
            if key_down_event.keystroke.key_char.is_some()
                && matches!(
                    cx.cursor_hide_mode,
                    CursorHideMode::OnTyping | CursorHideMode::OnTypingAndAction
                )
            {
                cx.platform.hide_cursor_until_mouse_moves();
            }
        }

        let Some(keystroke) = keystroke else {
            self.finish_dispatch_key_event(event, dispatch_path, self.context_stack(), cx);
            return;
        };

        cx.propagate_event = true;
        self.dispatch_keystroke_interceptors(event, self.context_stack(), cx);
        if !cx.propagate_event {
            self.finish_dispatch_key_event(event, dispatch_path, self.context_stack(), cx);
            return;
        }

        let mut currently_pending = self.pending_input.take().unwrap_or_default();
        if currently_pending.focus.is_some() && currently_pending.focus != self.focus {
            currently_pending = PendingInput::default();
        }

        let match_result = self.rendered_frame.dispatch_tree.dispatch_key(
            currently_pending.keystrokes,
            keystroke,
            &dispatch_path,
        );

        if !match_result.to_replay.is_empty() {
            self.replay_pending_input(match_result.to_replay, cx);
            cx.propagate_event = true;
        }

        if !match_result.pending.is_empty() {
            currently_pending.timer.take();
            currently_pending.keystrokes = match_result.pending;
            currently_pending.focus = self.focus;

            let text_input_requires_timeout = event
                .downcast_ref::<KeyDownEvent>()
                .filter(|key_down| key_down.keystroke.key_char.is_some())
                .and_then(|_| self.platform_window.take_input_handler())
                .map_or(false, |mut input_handler| {
                    let accepts = input_handler.accepts_text_input(self, cx);
                    self.platform_window.set_input_handler(input_handler);
                    accepts
                });

            currently_pending.needs_timeout |=
                match_result.pending_has_binding || text_input_requires_timeout;

            if currently_pending.needs_timeout {
                currently_pending.timer = Some(self.spawn(cx, async move |cx| {
                    cx.background_executor.timer(Duration::from_secs(1)).await;
                    cx.update(move |window, cx| {
                        let Some(currently_pending) = window
                            .pending_input
                            .take()
                            .filter(|pending| pending.focus == window.focus)
                        else {
                            return;
                        };

                        let node_id = window.focus_node_id_in_rendered_frame(window.focus);
                        let dispatch_path =
                            window.rendered_frame.dispatch_tree.dispatch_path(node_id);

                        let to_replay = window
                            .rendered_frame
                            .dispatch_tree
                            .flush_dispatch(currently_pending.keystrokes, &dispatch_path);

                        window.pending_input_changed(cx);
                        window.replay_pending_input(to_replay, cx)
                    })
                    .log_err();
                }));
            } else {
                currently_pending.timer = None;
            }
            self.pending_input = Some(currently_pending);
            self.pending_input_changed(cx);
            cx.propagate_event = false;
            return;
        }

        let skip_bindings = event
            .downcast_ref::<KeyDownEvent>()
            .filter(|key_down_event| key_down_event.prefer_character_input)
            .map(|_| {
                self.platform_window
                    .take_input_handler()
                    .map_or(false, |mut input_handler| {
                        let accepts = input_handler.accepts_text_input(self, cx);
                        self.platform_window.set_input_handler(input_handler);
                        // If modifiers are not excessive (e.g. AltGr), and the input handler is accepting text input,
                        // we prefer the text input over bindings.
                        accepts
                    })
            })
            .unwrap_or(false);

        if !skip_bindings {
            for binding in match_result.bindings {
                self.dispatch_action_on_node(node_id, binding.action.as_ref(), cx);
                if !cx.propagate_event {
                    self.dispatch_keystroke_observers(
                        event,
                        Some(binding.action),
                        match_result.context_stack,
                        cx,
                    );
                    self.pending_input_changed(cx);
                    return;
                }
            }
        }

        self.finish_dispatch_key_event(event, dispatch_path, match_result.context_stack, cx);
        self.pending_input_changed(cx);
    }

    fn finish_dispatch_key_event(
        &mut self,
        event: &dyn Any,
        dispatch_path: SmallVec<[DispatchNodeId; 32]>,
        context_stack: Vec<KeyContext>,
        cx: &mut App,
    ) {
        self.dispatch_key_down_up_event(event, &dispatch_path, cx);
        if !cx.propagate_event {
            return;
        }

        self.dispatch_modifiers_changed_event(event, &dispatch_path, cx);
        if !cx.propagate_event {
            return;
        }

        self.dispatch_keystroke_observers(event, None, context_stack, cx);
    }

    pub(crate) fn pending_input_changed(&mut self, cx: &mut App) {
        self.pending_input_observers
            .clone()
            .retain(&(), |callback| callback(self, cx));
    }

    fn defer_pending_input_changed(&self, cx: &mut App) {
        // Уведомляем наблюдателей в конце цикла эффектов, чтобы избежать
        // повторного заимствования сущностей при смене фокуса.
        let window_handle = self.handle;
        cx.defer(move |cx| {
            window_handle
                .update(cx, |_, window, cx| {
                    window.pending_input_changed(cx);
                })
                .ok();
        });
    }

    fn dispatch_key_down_up_event(
        &mut self,
        event: &dyn Any,
        dispatch_path: &SmallVec<[DispatchNodeId; 32]>,
        cx: &mut App,
    ) {
        // Capture phase
        for node_id in dispatch_path {
            let node = self.rendered_frame.dispatch_tree.node(*node_id);

            for key_listener in node.key_listeners.clone() {
                key_listener(event, DispatchPhase::Capture, self, cx);
                if !cx.propagate_event {
                    return;
                }
            }
        }

        // Bubble phase
        for node_id in dispatch_path.iter().rev() {
            // Handle low level key events
            let node = self.rendered_frame.dispatch_tree.node(*node_id);
            for key_listener in node.key_listeners.clone() {
                key_listener(event, DispatchPhase::Bubble, self, cx);
                if !cx.propagate_event {
                    return;
                }
            }
        }
    }

    fn dispatch_modifiers_changed_event(
        &mut self,
        event: &dyn Any,
        dispatch_path: &SmallVec<[DispatchNodeId; 32]>,
        cx: &mut App,
    ) {
        let Some(event) = event.downcast_ref::<ModifiersChangedEvent>() else {
            return;
        };
        for node_id in dispatch_path.iter().rev() {
            let node = self.rendered_frame.dispatch_tree.node(*node_id);
            for listener in node.modifiers_changed_listeners.clone() {
                listener(event, self, cx);
                if !cx.propagate_event {
                    return;
                }
            }
        }
    }

    /// Pending input that can still complete a binding. Input left over from a previous focus can
    /// never complete one.
    fn active_pending_input(&self) -> Option<&PendingInput> {
        self.pending_input
            .as_ref()
            .filter(|pending_input| pending_input.focus == self.focus)
    }

    /// Determine whether a potential multi-stroke key binding is in progress on this window.
    pub fn has_pending_keystrokes(&self) -> bool {
        self.active_pending_input().is_some()
    }

    pub(crate) fn clear_pending_keystrokes(&mut self) {
        if self.pending_input.take().is_some() && !self.pending_input_changed_scheduled {
            self.pending_input_changed_scheduled = true;
            self.on_next_frame(|window, cx| {
                window.pending_input_changed_scheduled = false;
                window.pending_input_changed(cx);
            });
        }
    }

    pub(crate) fn clear_pending_keystrokes_with_cx(&mut self, cx: &mut App) {
        if self.pending_input.take().is_some() {
            self.defer_pending_input_changed(cx);
        }
    }

    /// Returns the currently pending input keystrokes that might result in a multi-stroke key binding.
    pub fn pending_input_keystrokes(&self) -> Option<&[Keystroke]> {
        self.active_pending_input()
            .map(|pending_input| pending_input.keystrokes.as_slice())
    }

    fn replay_pending_input(&mut self, replays: SmallVec<[Replay; 1]>, cx: &mut App) {
        let node_id = self.focus_node_id_in_rendered_frame(self.focus);
        let dispatch_path = self.rendered_frame.dispatch_tree.dispatch_path(node_id);

        'replay: for replay in replays {
            let event = KeyDownEvent {
                keystroke: replay.keystroke.clone(),
                is_held: false,
                prefer_character_input: true,
            };

            cx.propagate_event = true;
            for binding in replay.bindings {
                self.dispatch_action_on_node(node_id, binding.action.as_ref(), cx);
                if !cx.propagate_event {
                    self.dispatch_keystroke_observers(
                        &event,
                        Some(binding.action),
                        Vec::default(),
                        cx,
                    );
                    continue 'replay;
                }
            }

            self.dispatch_key_down_up_event(&event, &dispatch_path, cx);
            if !cx.propagate_event {
                continue 'replay;
            }
            if let Some(input) = replay.keystroke.key_char.as_ref().cloned()
                && let Some(mut input_handler) = self.platform_window.take_input_handler()
            {
                input_handler.dispatch_input(&input, self, cx);
                self.platform_window.set_input_handler(input_handler)
            }
        }
    }

    fn focus_node_id_in_rendered_frame(&self, focus_id: Option<FocusId>) -> DispatchNodeId {
        focus_id
            .and_then(|focus_id| {
                self.rendered_frame
                    .dispatch_tree
                    .focusable_node_id(focus_id)
            })
            .unwrap_or_else(|| self.rendered_frame.dispatch_tree.root_node_id())
    }

    fn dispatch_action_on_node(
        &mut self,
        node_id: DispatchNodeId,
        action: &dyn Action,
        cx: &mut App,
    ) {
        self.dispatch_action_on_node_inner(node_id, action, cx);

        if !cx.propagate_event
            && cx.cursor_hide_mode == CursorHideMode::OnTypingAndAction
            && self.last_input_was_keyboard()
        {
            cx.platform.hide_cursor_until_mouse_moves();
        }
    }

    fn dispatch_action_on_node_inner(
        &mut self,
        node_id: DispatchNodeId,
        action: &dyn Action,
        cx: &mut App,
    ) {
        let dispatch_path = self.rendered_frame.dispatch_tree.dispatch_path(node_id);

        // Capture phase for global actions.
        cx.propagate_event = true;
        if let Some(mut global_listeners) = cx
            .global_action_listeners
            .remove(&action.as_any().type_id())
        {
            for listener in &global_listeners {
                listener(action.as_any(), DispatchPhase::Capture, cx);
                if !cx.propagate_event {
                    break;
                }
            }

            global_listeners.extend(
                cx.global_action_listeners
                    .remove(&action.as_any().type_id())
                    .unwrap_or_default(),
            );

            cx.global_action_listeners
                .insert(action.as_any().type_id(), global_listeners);
        }

        if !cx.propagate_event {
            return;
        }

        // Capture phase for window actions.
        for node_id in &dispatch_path {
            let node = self.rendered_frame.dispatch_tree.node(*node_id);
            for DispatchActionListener {
                action_type,
                listener,
            } in node.action_listeners.clone()
            {
                let any_action = action.as_any();
                if action_type == any_action.type_id() {
                    listener(any_action, DispatchPhase::Capture, self, cx);

                    if !cx.propagate_event {
                        return;
                    }
                }
            }
        }

        // Bubble phase for window actions.
        for node_id in dispatch_path.iter().rev() {
            let node = self.rendered_frame.dispatch_tree.node(*node_id);
            for DispatchActionListener {
                action_type,
                listener,
            } in node.action_listeners.clone()
            {
                let any_action = action.as_any();
                if action_type == any_action.type_id() {
                    cx.propagate_event = false; // Actions stop propagation by default during the bubble phase
                    listener(any_action, DispatchPhase::Bubble, self, cx);

                    if !cx.propagate_event {
                        return;
                    }
                }
            }
        }

        // Bubble phase for global actions.
        if let Some(mut global_listeners) = cx
            .global_action_listeners
            .remove(&action.as_any().type_id())
        {
            for listener in global_listeners.iter().rev() {
                cx.propagate_event = false; // Actions stop propagation by default during the bubble phase

                listener(action.as_any(), DispatchPhase::Bubble, cx);
                if !cx.propagate_event {
                    break;
                }
            }

            global_listeners.extend(
                cx.global_action_listeners
                    .remove(&action.as_any().type_id())
                    .unwrap_or_default(),
            );

            cx.global_action_listeners
                .insert(action.as_any().type_id(), global_listeners);
        }
    }

    /// Register the given handler to be invoked whenever the global of the given type
    /// is updated.
    pub fn observe_global<G: Global>(
        &mut self,
        cx: &mut App,
        f: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Subscription {
        let window_handle = self.handle;
        let (subscription, activate) = cx.global_observers.insert(
            TypeId::of::<G>(),
            Box::new(move |cx| {
                window_handle
                    .update(cx, |_, window, cx| f(window, cx))
                    .is_ok()
            }),
        );
        cx.defer(move |_| activate());
        subscription
    }

    /// Focus the current window and bring it to the foreground at the platform level.
    pub fn activate_window(&self) {
        self.platform_window.activate();
    }

    /// Minimize the current window at the platform level.
    pub fn minimize_window(&self) {
        self.platform_window.minimize();
    }

    /// Toggle full screen status on the current window at the platform level.
    pub fn toggle_fullscreen(&self) {
        self.platform_window.toggle_fullscreen();
    }

    /// Updates the IME panel position suggestions for languages like japanese, chinese.
    pub fn invalidate_character_coordinates(&self) {
        self.on_next_frame(|window, cx| {
            if let Some(mut input_handler) = window.platform_window.take_input_handler() {
                if let Some(bounds) = input_handler.selected_bounds(window, cx) {
                    window.platform_window.update_ime_position(bounds);
                }
                window.platform_window.set_input_handler(input_handler);
            }
        });
    }

    /// Present a platform dialog.
    /// The provided message will be presented, along with buttons for each answer.
    /// When a button is clicked, the returned Receiver will receive the index of the clicked button.
    pub fn prompt<T>(
        &mut self,
        level: PromptLevel,
        message: &str,
        detail: Option<&str>,
        answers: &[T],
        cx: &mut App,
    ) -> oneshot::Receiver<usize>
    where
        T: Clone + Into<PromptButton>,
    {
        let prompt_builder = cx.prompt_builder.take();
        let Some(prompt_builder) = prompt_builder else {
            unreachable!("Re-entrant window prompting is not supported by GPUI");
        };

        let answers = answers
            .iter()
            .map(|answer| answer.clone().into())
            .collect::<Vec<_>>();

        let receiver = match &prompt_builder {
            PromptBuilder::Default => self
                .platform_window
                .prompt(level, message, detail, &answers)
                .unwrap_or_else(|| {
                    self.build_custom_prompt(&prompt_builder, level, message, detail, &answers, cx)
                }),
            PromptBuilder::Custom(_) => {
                self.build_custom_prompt(&prompt_builder, level, message, detail, &answers, cx)
            }
        };

        cx.prompt_builder = Some(prompt_builder);

        receiver
    }

    fn build_custom_prompt(
        &mut self,
        prompt_builder: &PromptBuilder,
        level: PromptLevel,
        message: &str,
        detail: Option<&str>,
        answers: &[PromptButton],
        cx: &mut App,
    ) -> oneshot::Receiver<usize> {
        let (sender, receiver) = oneshot::channel();
        let handle = PromptHandle::new(sender);
        let handle = (prompt_builder)(level, message, detail, answers, handle, self, cx);
        self.prompt = Some(handle);
        receiver
    }

    /// Returns the current context stack.
    pub fn context_stack(&self) -> Vec<KeyContext> {
        if self.rendered_frame.dispatch_tree.is_empty() {
            return Vec::new();
        }
        let node_id = self.focus_node_id_in_rendered_frame(self.focus);
        let dispatch_tree = &self.rendered_frame.dispatch_tree;
        dispatch_tree
            .dispatch_path(node_id)
            .iter()
            .filter_map(move |&node_id| dispatch_tree.node(node_id).context.clone())
            .collect()
    }

    /// Returns all available actions for the focused element.
    pub fn available_actions(&self, cx: &App) -> Vec<Box<dyn Action>> {
        let mut actions = if self.rendered_frame.dispatch_tree.is_empty() {
            Vec::new()
        } else {
            let node_id = self.focus_node_id_in_rendered_frame(self.focus);
            self.rendered_frame.dispatch_tree.available_actions(node_id)
        };
        for action_type in cx.global_action_listeners.keys() {
            if let Err(ix) = actions.binary_search_by_key(action_type, |a| a.as_any().type_id()) {
                let action = cx.actions.build_action_type(action_type).ok();
                if let Some(action) = action {
                    actions.insert(ix, action);
                }
            }
        }
        actions
    }

    /// Returns key bindings that invoke an action on the currently focused element. Bindings are
    /// returned in the order they were added. For display, the last binding should take precedence.
    pub fn bindings_for_action(&self, action: &dyn Action) -> Vec<KeyBinding> {
        self.rendered_frame
            .dispatch_tree
            .bindings_for_action(action, &self.rendered_frame.dispatch_tree.context_stack)
    }

    /// Returns the highest precedence key binding that invokes an action on the currently focused
    /// element. This is more efficient than getting the last result of `bindings_for_action`.
    pub fn highest_precedence_binding_for_action(&self, action: &dyn Action) -> Option<KeyBinding> {
        self.rendered_frame
            .dispatch_tree
            .highest_precedence_binding_for_action(
                action,
                &self.rendered_frame.dispatch_tree.context_stack,
            )
    }

    /// Returns the key bindings for an action in a context.
    pub fn bindings_for_action_in_context(
        &self,
        action: &dyn Action,
        context: KeyContext,
    ) -> Vec<KeyBinding> {
        let dispatch_tree = &self.rendered_frame.dispatch_tree;
        dispatch_tree.bindings_for_action(action, &[context])
    }

    /// Returns the highest precedence key binding for an action in a context. This is more
    /// efficient than getting the last result of `bindings_for_action_in_context`.
    pub fn highest_precedence_binding_for_action_in_context(
        &self,
        action: &dyn Action,
        context: KeyContext,
    ) -> Option<KeyBinding> {
        let dispatch_tree = &self.rendered_frame.dispatch_tree;
        dispatch_tree.highest_precedence_binding_for_action(action, &[context])
    }

    /// Returns any bindings that would invoke an action on the given focus handle if it were
    /// focused. Bindings are returned in the order they were added. For display, the last binding
    /// should take precedence.
    pub fn bindings_for_action_in(
        &self,
        action: &dyn Action,
        focus_handle: &FocusHandle,
    ) -> Vec<KeyBinding> {
        let dispatch_tree = &self.rendered_frame.dispatch_tree;
        let Some(context_stack) = self.context_stack_for_focus_handle(focus_handle) else {
            return vec![];
        };
        dispatch_tree.bindings_for_action(action, &context_stack)
    }

    /// Returns the highest precedence key binding that would invoke an action on the given focus
    /// handle if it were focused. This is more efficient than getting the last result of
    /// `bindings_for_action_in`.
    pub fn highest_precedence_binding_for_action_in(
        &self,
        action: &dyn Action,
        focus_handle: &FocusHandle,
    ) -> Option<KeyBinding> {
        let dispatch_tree = &self.rendered_frame.dispatch_tree;
        let context_stack = self.context_stack_for_focus_handle(focus_handle)?;
        dispatch_tree.highest_precedence_binding_for_action(action, &context_stack)
    }

    fn context_stack_for_focus_handle(
        &self,
        focus_handle: &FocusHandle,
    ) -> Option<Vec<KeyContext>> {
        let dispatch_tree = &self.rendered_frame.dispatch_tree;
        let node_id = dispatch_tree.focusable_node_id(focus_handle.id)?;
        let context_stack: Vec<_> = dispatch_tree
            .dispatch_path(node_id)
            .into_iter()
            .filter_map(|node_id| dispatch_tree.node(node_id).context.clone())
            .collect();
        Some(context_stack)
    }

    /// Returns a generic event listener that invokes the given listener with the view and context associated with the given view handle.
    pub fn listener_for<T: 'static, E>(
        &self,
        view: &Entity<T>,
        f: impl Fn(&mut T, &E, &mut Window, &mut Context<T>) + 'static,
    ) -> impl Fn(&E, &mut Window, &mut App) + 'static {
        let view = view.downgrade();
        move |e: &E, window: &mut Window, cx: &mut App| {
            view.update(cx, |view, cx| f(view, e, window, cx)).ok();
        }
    }

    /// Returns a generic handler that invokes the given handler with the view and context associated with the given view handle.
    pub fn handler_for<E: 'static, Callback: Fn(&mut E, &mut Window, &mut Context<E>) + 'static>(
        &self,
        entity: &Entity<E>,
        f: Callback,
    ) -> impl Fn(&mut Window, &mut App) + 'static {
        let entity = entity.downgrade();
        move |window: &mut Window, cx: &mut App| {
            entity.update(cx, |entity, cx| f(entity, window, cx)).ok();
        }
    }

    /// Register a callback that can interrupt the closing of the current window based the returned boolean.
    /// If the callback returns false, the window won't be closed.
    pub fn on_window_should_close(
        &self,
        cx: &App,
        f: impl Fn(&mut Window, &mut App) -> bool + 'static,
    ) {
        let mut cx = self.to_async(cx);
        self.platform_window.on_should_close(Box::new(move || {
            cx.update(|window, cx| f(window, cx)).unwrap_or(true)
        }))
    }

    /// Register an action listener on this node for the next frame. The type of action
    /// is determined by the first parameter of the given listener. When the next frame is rendered
    /// the listener will be cleared.
    ///
    /// This is a fairly low-level method, so prefer using action handlers on elements unless you have
    /// a specific need to register a listener yourself.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn on_action(
        &mut self,
        action_type: TypeId,
        listener: impl Fn(&dyn Any, DispatchPhase, &mut Window, &mut App) + 'static,
    ) {
        self.invalidator.debug_assert_paint();

        self.next_frame
            .dispatch_tree
            .on_action(action_type, Rc::new(listener));
    }

    /// Register a capturing action listener on this node for the next frame if the condition is true.
    /// The type of action is determined by the first parameter of the given listener. When the next
    /// frame is rendered the listener will be cleared.
    ///
    /// This is a fairly low-level method, so prefer using action handlers on elements unless you have
    /// a specific need to register a listener yourself.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn on_action_when(
        &mut self,
        condition: bool,
        action_type: TypeId,
        listener: impl Fn(&dyn Any, DispatchPhase, &mut Window, &mut App) + 'static,
    ) {
        self.invalidator.debug_assert_paint();

        if condition {
            self.next_frame
                .dispatch_tree
                .on_action(action_type, Rc::new(listener));
        }
    }

    /// Read information about the GPU backing this window.
    /// Currently returns None on Mac and Windows.
    pub fn gpu_specs(&self) -> Option<GpuSpecs> {
        self.platform_window.gpu_specs()
    }

    /// Perform titlebar double-click action.
    /// This is macOS specific.
    pub fn titlebar_double_click(&self) {
        self.platform_window
            .titlebar_double_click(self.is_resizable, self.is_minimizable);
    }

    /// Gets the window's title at the platform level.
    /// This is macOS specific.
    pub fn window_title(&self) -> String {
        self.platform_window.get_title()
    }

    /// Returns a list of all tabbed windows and their titles.
    /// This is macOS specific.
    pub fn tabbed_windows(&self) -> Option<Vec<SystemWindowTab>> {
        self.platform_window.tabbed_windows()
    }

    /// Returns the tab bar visibility.
    /// This is macOS specific.
    pub fn tab_bar_visible(&self) -> bool {
        self.platform_window.tab_bar_visible()
    }

    /// Merges all open windows into a single tabbed window.
    /// This is macOS specific.
    pub fn merge_all_windows(&self) {
        self.platform_window.merge_all_windows()
    }

    /// Moves the tab to a new containing window.
    /// This is macOS specific.
    pub fn move_tab_to_new_window(&self) {
        self.platform_window.move_tab_to_new_window()
    }

    /// Shows or hides the window tab overview.
    /// This is macOS specific.
    pub fn toggle_window_tab_overview(&self) {
        self.platform_window.toggle_window_tab_overview()
    }

    /// Sets the tabbing identifier for the window.
    /// This is macOS specific.
    pub fn set_tabbing_identifier(&self, tabbing_identifier: Option<String>) {
        self.platform_window
            .set_tabbing_identifier(tabbing_identifier)
    }

    /// Toggles the inspector mode on this window.
    #[cfg(any(feature = "inspector", debug_assertions))]
    pub fn toggle_inspector(&mut self, cx: &mut App) {
        self.inspector = match self.inspector {
            None => Some(cx.new(|_| Inspector::new())),
            Some(_) => None,
        };
        self.refresh();
    }

    /// Returns true if the window is in inspector mode.
    pub fn is_inspector_picking(&self, _cx: &App) -> bool {
        #[cfg(any(feature = "inspector", debug_assertions))]
        {
            if let Some(inspector) = &self.inspector {
                return inspector.read(_cx).is_picking();
            }
        }
        false
    }

    /// Executes the provided function with mutable access to an inspector state.
    #[cfg(any(feature = "inspector", debug_assertions))]
    pub fn with_inspector_state<T: 'static, R>(
        &mut self,
        _inspector_id: Option<&crate::InspectorElementId>,
        cx: &mut App,
        f: impl FnOnce(&mut Option<T>, &mut Self) -> R,
    ) -> R {
        if let Some(inspector_id) = _inspector_id
            && let Some(inspector) = &self.inspector
        {
            let inspector = inspector.clone();
            let active_element_id = inspector.read(cx).active_element_id();
            if Some(inspector_id) == active_element_id {
                return inspector.update(cx, |inspector, _cx| {
                    inspector.with_active_element_state(self, f)
                });
            }
        }
        f(&mut None, self)
    }

    #[cfg(any(feature = "inspector", debug_assertions))]
    pub(crate) fn build_inspector_element_id(
        &mut self,
        path: crate::InspectorElementPath,
    ) -> crate::InspectorElementId {
        self.invalidator.debug_assert_paint_or_prepaint();
        let path = Rc::new(path);
        let next_instance_id = self
            .next_frame
            .next_inspector_instance_ids
            .entry(path.clone())
            .or_insert(0);
        let instance_id = *next_instance_id;
        *next_instance_id += 1;
        crate::InspectorElementId { path, instance_id }
    }

    #[cfg(any(feature = "inspector", debug_assertions))]
    fn prepaint_inspector(&mut self, inspector_width: Pixels, cx: &mut App) -> Option<AnyElement> {
        if let Some(inspector) = self.inspector.take() {
            let mut inspector_element = AnyView::from(inspector.clone()).into_any_element();
            inspector_element.prepaint_as_root(
                point(self.viewport_size.width - inspector_width, px(0.0)),
                size(inspector_width, self.viewport_size.height).into(),
                self,
                cx,
            );
            self.inspector = Some(inspector);
            Some(inspector_element)
        } else {
            None
        }
    }

    #[cfg(any(feature = "inspector", debug_assertions))]
    fn paint_inspector(&mut self, mut inspector_element: Option<AnyElement>, cx: &mut App) {
        if let Some(mut inspector_element) = inspector_element {
            inspector_element.paint(self, cx);
        };
    }

    /// Registers a hitbox that can be used for inspector picking mode, allowing users to select and
    /// inspect UI elements by clicking on them.
    #[cfg(any(feature = "inspector", debug_assertions))]
    pub fn insert_inspector_hitbox(
        &mut self,
        hitbox_id: HitboxId,
        inspector_id: Option<&crate::InspectorElementId>,
        cx: &App,
    ) {
        self.invalidator.debug_assert_paint_or_prepaint();
        if !self.is_inspector_picking(cx) {
            return;
        }
        if let Some(inspector_id) = inspector_id {
            self.next_frame
                .inspector_hitboxes
                .insert(hitbox_id, inspector_id.clone());
        }
    }

    #[cfg(any(feature = "inspector", debug_assertions))]
    fn paint_inspector_hitbox(&mut self, cx: &App) {
        if let Some(inspector) = self.inspector.as_ref() {
            let inspector = inspector.read(cx);
            if let Some((hitbox_id, _)) = self.hovered_inspector_hitbox(inspector, &self.next_frame)
                && let Some(hitbox) = self
                    .next_frame
                    .hitboxes
                    .iter()
                    .find(|hitbox| hitbox.id == hitbox_id)
            {
                self.paint_quad(crate::fill(hitbox.bounds, crate::rgba(0x61afef4d)));
            }
        }
    }

    #[cfg(any(feature = "inspector", debug_assertions))]
    fn handle_inspector_mouse_event(&mut self, event: &dyn Any, cx: &mut App) {
        let Some(inspector) = self.inspector.clone() else {
            return;
        };
        if event.downcast_ref::<MouseMoveEvent>().is_some() {
            inspector.update(cx, |inspector, _cx| {
                if let Some((_, inspector_id)) =
                    self.hovered_inspector_hitbox(inspector, &self.rendered_frame)
                {
                    inspector.hover(inspector_id, self);
                }
            });
        } else if event.downcast_ref::<crate::MouseDownEvent>().is_some() {
            inspector.update(cx, |inspector, _cx| {
                if let Some((_, inspector_id)) =
                    self.hovered_inspector_hitbox(inspector, &self.rendered_frame)
                {
                    inspector.select(inspector_id, self);
                }
            });
        } else if let Some(event) = event.downcast_ref::<crate::ScrollWheelEvent>() {
            // This should be kept in sync with SCROLL_LINES in x11 platform.
            const SCROLL_LINES: f32 = 3.0;
            const SCROLL_PIXELS_PER_LAYER: f32 = 36.0;
            let delta_y = event
                .delta
                .pixel_delta(px(SCROLL_PIXELS_PER_LAYER / SCROLL_LINES))
                .y;
            if let Some(inspector) = self.inspector.clone() {
                inspector.update(cx, |inspector, _cx| {
                    if let Some(depth) = inspector.pick_depth.as_mut() {
                        *depth += f32::from(delta_y) / SCROLL_PIXELS_PER_LAYER;
                        let max_depth = self.mouse_hit_test.ids.len() as f32 - 0.5;
                        if *depth < 0.0 {
                            *depth = 0.0;
                        } else if *depth > max_depth {
                            *depth = max_depth;
                        }
                        if let Some((_, inspector_id)) =
                            self.hovered_inspector_hitbox(inspector, &self.rendered_frame)
                        {
                            inspector.set_active_element_id(inspector_id, self);
                        }
                    }
                });
            }
        }
    }

    #[cfg(any(feature = "inspector", debug_assertions))]
    fn hovered_inspector_hitbox(
        &self,
        inspector: &Inspector,
        frame: &Frame,
    ) -> Option<(HitboxId, crate::InspectorElementId)> {
        if let Some(pick_depth) = inspector.pick_depth {
            let depth = (pick_depth as i64).try_into().unwrap_or(0);
            let max_skipped = self.mouse_hit_test.ids.len().saturating_sub(1);
            let skip_count = (depth as usize).min(max_skipped);
            for hitbox_id in self.mouse_hit_test.ids.iter().skip(skip_count) {
                if let Some(inspector_id) = frame.inspector_hitboxes.get(hitbox_id) {
                    return Some((*hitbox_id, inspector_id.clone()));
                }
            }
        }
        None
    }

    /// For testing: set the current modifier keys state.
    /// This does not generate any events.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_modifiers(&mut self, modifiers: Modifiers) {
        self.modifiers = modifiers;
    }

    pub(crate) fn should_build_accessibility_tree(&self) -> bool {
        cfg!(any(
            test,
            feature = "test-support",
            feature = "testing-hooks"
        )) || self.platform_window.is_accessibility_active()
    }

    /// Dispatches an AccessKit action request against the window's accessibility tree.
    pub fn perform_a11y_action(
        &mut self,
        target: accesskit::NodeId,
        action: accesskit::Action,
        data: Option<accesskit::ActionData>,
        cx: &mut App,
    ) {
        let request = accesskit::ActionRequest {
            action,
            target_tree: accesskit::TreeId::ROOT,
            target_node: target,
            data,
        };
        self.handle_accessibility_action(&request, cx);
    }

    pub(crate) fn handle_accessibility_action(
        &mut self,
        request: &accesskit::ActionRequest,
        cx: &mut App,
    ) -> bool {
        if let Some(element) = self.accessibility.target(request) {
            if request.action == accesskit::Action::Focus
                && let Some(focus) = &element.focus
            {
                focus.focus(self);
                return true;
            }
            if element.node.supports_action(request.action)
                && let Some(handler) = &element.action
            {
                handler(request, self, cx);
                return true;
            }
            match request.action {
                accesskit::Action::Click => {
                    if let Some(rect) = element.node.bounds()
                        && !rect.is_empty()
                    {
                        let center = point(
                            px(((rect.x0 + rect.x1) * 0.5) as f32),
                            px(((rect.y0 + rect.y1) * 0.5) as f32),
                        );
                        self.dispatch_event(
                            PlatformInput::MouseDown(MouseDownEvent {
                                button: MouseButton::Left,
                                position: center,
                                modifiers: Modifiers::default(),
                                click_count: 1,
                                first_mouse: false,
                            }),
                            cx,
                        );
                        self.dispatch_event(
                            PlatformInput::MouseUp(MouseUpEvent {
                                button: MouseButton::Left,
                                position: center,
                                modifiers: Modifiers::default(),
                                click_count: 1,
                            }),
                            cx,
                        );
                        return true;
                    }
                }
                accesskit::Action::Blur => {
                    self.blur();
                    return true;
                }
                _ => {}
            }
        } else if request.action == accesskit::Action::Blur {
            self.blur();
            return true;
        }
        false
    }

    /// Returns the monotonic identifier of the most recently rendered frame.
    #[cfg(feature = "testing-hooks")]
    pub fn testing_frame_id(&self) -> u64 {
        self.testing_frame_id
    }

    /// Returns `true` when the window has pending layout/paint invalidations
    /// or scheduled `on_next_frame` callbacks (such as active animations).
    #[cfg(feature = "testing-hooks")]
    pub fn testing_is_dirty(&self) -> bool {
        self.invalidator.is_dirty()
            || !self.dirty_views.is_empty()
            || !self.next_frame_callbacks.borrow().is_empty()
    }

    /// Returns a detailed breakdown of why the window is currently dirty or unsettled.
    #[cfg(feature = "testing-hooks")]
    pub fn testing_settle_diagnostics(&self) -> crate::testing_hooks::TestingSettleDiagnostics {
        let mut dirty_views: Vec<EntityId> = self.dirty_views.iter().copied().collect();
        dirty_views.sort_unstable();
        let active_animations: Vec<String> = self
            .rendered_frame
            .testing_active_animations
            .iter()
            .map(|(identifier, _)| identifier.clone())
            .collect();
        let has_repeating_animation = self
            .rendered_frame
            .testing_active_animations
            .iter()
            .any(|(_, is_repeating)| *is_repeating);
        crate::testing_hooks::TestingSettleDiagnostics {
            is_dirty: self.testing_is_dirty(),
            window_invalidated: self.invalidator.is_dirty(),
            dirty_view_count: dirty_views.len(),
            dirty_views,
            next_frame_callback_count: self.next_frame_callbacks.borrow().len(),
            active_animation_count: active_animations.len(),
            active_animations,
            has_repeating_animation,
        }
    }

    /// Synchronously drains pending `on_next_frame` callbacks and executes layout, prepaint,
    /// and paint to produce a fresh `rendered_frame` even when the platform `CVDisplayLink`
    /// is stopped (hidden window or locked screen).
    #[cfg(feature = "testing-hooks")]
    pub fn testing_draw_now(&mut self, cx: &mut App) -> u64 {
        let next_frame_callbacks = self.next_frame_callbacks.take();
        for callback in next_frame_callbacks {
            callback(self, cx);
        }
        let arena_clear = self.draw(cx);
        arena_clear.clear();
        self.testing_frame_id
    }

    /// Dispatches a real [`PlatformInput`] event through the full GPUI hit-test and
    /// capture/bubble dispatch pipeline, returning a public summary of the dispatch outcome.
    #[cfg(feature = "testing-hooks")]
    pub fn testing_dispatch_input(
        &mut self,
        event: PlatformInput,
        cx: &mut App,
    ) -> crate::testing_hooks::TestingDispatchResult {
        let result = self.dispatch_event(event, cx);
        crate::testing_hooks::TestingDispatchResult {
            propagate: result.propagate,
            default_prevented: result.default_prevented,
        }
    }

    /// Dispatches an AccessKit [`accesskit::ActionRequest`] through the real GPUI accessibility
    /// routing table (`AccessibilityTree::target`), returning `true` if a live handler or focus
    /// target handled the request.
    #[cfg(feature = "testing-hooks")]
    pub fn testing_dispatch_accessibility_action(
        &mut self,
        request: accesskit::ActionRequest,
        cx: &mut App,
    ) -> bool {
        self.handle_accessibility_action(&request, cx)
    }

    /// Returns the native OS window identifier (on macOS, the `CGWindowID` from `NSWindow.windowNumber`)
    /// when backed by a real platform window.
    #[cfg(feature = "testing-hooks")]
    pub fn testing_native_window_id(&self) -> Option<u32> {
        self.platform_window.testing_native_window_id()
    }

    /// Returns the most recent AccessKit [`accesskit::TreeUpdate`] emitted for this window.
    #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
    pub fn testing_accessibility_tree(&self) -> Option<accesskit::TreeUpdate> {
        self.platform_window
            .testing_accessibility_tree()
            .or_else(|| self.accessibility.last_tree_update().cloned())
    }

    /// Advances the window's virtual animation clock by `delta`, switching [`crate::AnimationElement`]
    /// evaluation from wall-clock `Instant::now()` to deterministic virtual time.
    #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
    pub fn testing_advance_animation_clock(&mut self, delta: Duration) {
        let current = self.testing_animation_clock.unwrap_or(Duration::ZERO);
        self.testing_animation_clock = Some(current.saturating_add(delta));
        self.refresh();
    }

    /// Resets the window's animation clock back to wall-clock `Instant::now()`.
    #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
    pub fn testing_reset_animation_clock(&mut self) {
        self.testing_animation_clock = None;
        self.refresh();
    }

    /// Returns the current virtual animation clock position, or `None` when wall-clock time is active.
    #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
    pub fn testing_animation_clock(&self) -> Option<Duration> {
        self.testing_animation_clock
    }

    /// Enables or disables reduced-motion mode for [`crate::AnimationElement`] instances in this window.
    #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
    pub fn testing_set_reduced_motion(&mut self, reduced: bool) {
        if self.testing_reduced_motion != reduced {
            self.testing_reduced_motion = reduced;
            self.refresh();
        }
    }

    /// Returns whether reduced-motion mode is currently enabled for this window.
    #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
    pub fn testing_reduced_motion(&self) -> bool {
        self.testing_reduced_motion
    }

    /// Directly inserts text through the active `PlatformInputHandler` (`replace_text_in_range`),
    /// distinct from physical `KeyDown`/`KeyUp` events and OS IME composition.
    #[cfg(feature = "testing-hooks")]
    pub fn testing_insert_text(&mut self, text: &str, cx: &mut App) -> bool {
        let Some(mut input_handler) = self.platform_window.take_input_handler() else {
            return false;
        };
        input_handler.dispatch_input(text, self, cx);
        self.platform_window.set_input_handler(input_handler);
        true
    }

    /// Overrides the window's effective display scale factor for deterministic offscreen rendering.
    #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
    pub fn testing_set_scale_factor(&mut self, scale: Option<f32>) {
        self.platform_window
            .testing_set_scale_factor_override(scale);
        self.scale_factor = self.platform_window.scale_factor();
        self.refresh();
    }

    /// Synchronously overrides the window's logical viewport size and notifies bounds observers
    /// without waiting for asynchronous platform resize callbacks (such as `NSWindow::setContentSize_`).
    #[cfg(feature = "testing-hooks")]
    pub fn testing_set_viewport_size(&mut self, viewport_size: Size<Pixels>, cx: &mut App) {
        self.platform_window
            .testing_set_viewport_size_override(Some(viewport_size));
        self.bounds_changed(cx);
    }

    /// Synchronously overrides (or clears, with `None`) the window's [`WindowAppearance`] and
    /// notifies appearance observers without depending on the system `effectiveAppearance`.
    #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
    pub fn testing_set_appearance_override(
        &mut self,
        appearance: Option<WindowAppearance>,
        cx: &mut App,
    ) {
        self.platform_window
            .testing_set_appearance_override(appearance);
        self.appearance_changed(cx);
        self.refresh();
    }

    /// Renders the current frame offscreen on the platform GPU and reads back RGBA8 pixels.
    #[cfg(feature = "testing-hooks")]
    pub fn testing_render_offscreen(
        &mut self,
        cx: &mut App,
        request: crate::testing_hooks::OffscreenRenderRequest,
    ) -> anyhow::Result<crate::testing_hooks::OffscreenFrame> {
        if let Some(scale_override) = request.scale_override {
            if (self.scale_factor - scale_override).abs() > f32::EPSILON {
                self.testing_set_scale_factor(Some(scale_override));
                self.refresh();
            }
        }
        let cpu_draw_ns = if self.testing_frame_id == 0 || self.testing_is_dirty() {
            let draw_started = Instant::now();
            self.testing_draw_now(cx);
            u64::try_from(draw_started.elapsed().as_nanos()).unwrap_or(u64::MAX)
        } else {
            0
        };
        let mut frame = self.platform_window.testing_render_offscreen(
            &self.rendered_frame.scene,
            self.testing_frame_id,
            request,
        )?;
        frame.timing.cpu_draw_ns = cpu_draw_ns;
        Ok(frame)
    }

    /// Builds a snapshot of semantic and selector-annotated nodes from the last rendered frame,
    /// using the real GPUI `rendered_frame.hit_test(...)` to detect occlusion.
    #[cfg(feature = "testing-hooks")]
    pub fn testing_frame_snapshot(&self) -> crate::testing_hooks::TestingFrameSnapshot {
        use crate::accessibility::SemanticPaint;
        use crate::testing_hooks::{TestingFrameSnapshot, TestingSemanticNode};

        const ALL_ACCESSKIT_ACTIONS: &[accesskit::Action] = &[
            accesskit::Action::Click,
            accesskit::Action::Focus,
            accesskit::Action::Blur,
            accesskit::Action::Collapse,
            accesskit::Action::Expand,
            accesskit::Action::CustomAction,
            accesskit::Action::Decrement,
            accesskit::Action::Increment,
            accesskit::Action::HideTooltip,
            accesskit::Action::ShowTooltip,
            accesskit::Action::ReplaceSelectedText,
            accesskit::Action::ScrollDown,
            accesskit::Action::ScrollLeft,
            accesskit::Action::ScrollRight,
            accesskit::Action::ScrollUp,
            accesskit::Action::ScrollIntoView,
            accesskit::Action::ScrollToPoint,
            accesskit::Action::SetScrollOffset,
            accesskit::Action::SetTextSelection,
            accesskit::Action::SetSequentialFocusNavigationStartingPoint,
            accesskit::Action::SetValue,
            accesskit::Action::ShowContextMenu,
        ];

        let mut nodes = Vec::new();
        let mut seen_ids = FxHashSet::default();
        let mut parent_stack: Vec<String> = Vec::new();
        let mut focus_id_to_stable_id = self.rendered_frame.testing_focus_ids.clone();

        for event in &self.rendered_frame.semantic_paint {
            match event {
                SemanticPaint::Enter(element) => {
                    let stable_id = element
                        .testing
                        .selector
                        .clone()
                        .unwrap_or_else(|| format!("{:?}", element.scope));
                    if let Some(focus_handle) = &element.focus {
                        focus_id_to_stable_id.insert(focus_handle.id, stable_id.clone());
                    }
                    let accesskit_node_id = self.accessibility.node_id_for_element(element);
                    let accesskit_node = accesskit_node_id
                        .and_then(|node_id| self.accessibility.node(node_id))
                        .unwrap_or(&element.node);
                    let (bounds, raw_bounds, clipped) = if element.testing.raw_bounds.is_empty()
                        && element.testing.bounds.is_empty()
                    {
                        let fallback = element
                            .node
                            .bounds()
                            .map(|rect| {
                                Bounds::new(
                                    point(px(rect.x0 as f32), px(rect.y0 as f32)),
                                    size(
                                        px((rect.x1 - rect.x0) as f32),
                                        px((rect.y1 - rect.y0) as f32),
                                    ),
                                )
                            })
                            .unwrap_or_default();
                        (fallback, fallback, false)
                    } else {
                        (
                            element.testing.bounds,
                            element.testing.raw_bounds,
                            element.testing.clipped,
                        )
                    };
                    let hitbox_id = element.testing.hitbox_id.or_else(|| {
                        self.rendered_frame
                            .testing_node_hitboxes
                            .get(&stable_id)
                            .copied()
                    });
                    let (receives_input, covered_by) =
                        self.testing_evaluate_hit_test(bounds, hitbox_id);
                    let source_location = {
                        #[cfg(any(feature = "inspector", debug_assertions))]
                        {
                            hitbox_id
                                .and_then(|id| self.rendered_frame.inspector_hitboxes.get(&id))
                                .map(|inspector_id| inspector_id.path.source_location)
                        }
                        #[cfg(not(any(feature = "inspector", debug_assertions)))]
                        {
                            None
                        }
                    };
                    let focused = element
                        .focus
                        .as_ref()
                        .is_some_and(|handle| self.rendered_frame.focus == Some(handle.id));
                    let visible = !accesskit_node.is_hidden() && !bounds.is_empty();
                    let actions: Vec<accesskit::Action> = ALL_ACCESSKIT_ACTIONS
                        .iter()
                        .copied()
                        .filter(|action| accesskit_node.supports_action(*action))
                        .collect();
                    let error_message = accesskit_node.error_message().map(|error_node_id| {
                        self.accessibility
                            .node(error_node_id)
                            .and_then(|error_node| {
                                error_node
                                    .label()
                                    .or_else(|| error_node.value())
                                    .map(str::to_string)
                            })
                            .unwrap_or_else(|| format!("node-{}", error_node_id.0))
                    });
                    let parent_id = parent_stack.last().cloned();
                    parent_stack.push(stable_id.clone());
                    seen_ids.insert(stable_id.clone());
                    nodes.push(TestingSemanticNode {
                        stable_id,
                        role: format!("{:?}", accesskit_node.role()).to_lowercase(),
                        label: accesskit_node.label().map(str::to_string),
                        parent_id,
                        bounds,
                        raw_bounds,
                        visible,
                        enabled: !accesskit_node.is_disabled(),
                        focused,
                        clipped,
                        receives_input: visible && receives_input,
                        covered_by,
                        hitbox_id,
                        accesskit_node_id,
                        value: accesskit_node.value().map(str::to_string),
                        numeric_value: accesskit_node.numeric_value(),
                        toggled: accesskit_node.toggled(),
                        expanded: accesskit_node.is_expanded(),
                        selected: accesskit_node.is_selected(),
                        level: accesskit_node.level(),
                        actions,
                        placeholder: accesskit_node.placeholder().map(str::to_string),
                        error_message,
                        source_location,
                    });
                }
                SemanticPaint::Exit => {
                    parent_stack.pop();
                }
            }
        }

        let focused_stable_id = self.rendered_frame.focus.map(|focus_id| {
            focus_id_to_stable_id
                .get(&focus_id)
                .cloned()
                .unwrap_or_else(|| format!("focus-{}", slotmap::Key::data(&focus_id).as_ffi()))
        });

        let mut debug_entries: Vec<(&String, &Bounds<Pixels>)> =
            self.rendered_frame.debug_bounds.iter().collect();
        debug_entries.sort_by_key(|(left, _)| *left);

        for (selector, &fallback_bounds) in debug_entries {
            if seen_ids.contains(selector) {
                continue;
            }
            let (bounds, raw_bounds, visible, clipped) = self
                .rendered_frame
                .testing_debug_bounds
                .get(selector)
                .map(|entry| (entry.bounds, entry.raw_bounds, entry.visible, entry.clipped))
                .unwrap_or((
                    fallback_bounds,
                    fallback_bounds,
                    !fallback_bounds.is_empty(),
                    false,
                ));
            let hitbox_id = self
                .rendered_frame
                .testing_node_hitboxes
                .get(selector)
                .copied();
            let (receives_input, covered_by) = self.testing_evaluate_hit_test(bounds, hitbox_id);
            let source_location = {
                #[cfg(any(feature = "inspector", debug_assertions))]
                {
                    hitbox_id
                        .and_then(|id| self.rendered_frame.inspector_hitboxes.get(&id))
                        .map(|inspector_id| inspector_id.path.source_location)
                }
                #[cfg(not(any(feature = "inspector", debug_assertions)))]
                {
                    None
                }
            };
            let focused = focused_stable_id.as_deref() == Some(selector.as_str());
            nodes.push(TestingSemanticNode {
                stable_id: selector.clone(),
                role: "generic".to_string(),
                label: None,
                parent_id: None,
                bounds,
                raw_bounds,
                visible,
                enabled: true,
                focused,
                clipped,
                receives_input: visible && receives_input,
                covered_by,
                hitbox_id,
                accesskit_node_id: None,
                value: None,
                numeric_value: None,
                toggled: None,
                expanded: None,
                selected: None,
                level: None,
                actions: Vec::new(),
                placeholder: None,
                error_message: None,
                source_location,
            });
        }

        let resolve_focus_id = |focus_id: FocusId| -> String {
            focus_id_to_stable_id
                .get(&focus_id)
                .cloned()
                .unwrap_or_else(|| format!("focus-{}", slotmap::Key::data(&focus_id).as_ffi()))
        };
        let focus_path = self
            .rendered_frame
            .focus_path()
            .into_iter()
            .map(resolve_focus_id)
            .collect();
        let tab_order = self
            .rendered_frame
            .tab_stops
            .ordered_focus_ids(&self.rendered_frame.dispatch_tree)
            .into_iter()
            .map(resolve_focus_id)
            .collect();

        TestingFrameSnapshot {
            frame_id: self.testing_frame_id,
            viewport: self.viewport_size,
            scale_factor: self.scale_factor,
            window_active: self.rendered_frame.window_active,
            focused_node_id: focused_stable_id,
            focus_path,
            tab_order,
            nodes,
        }
    }

    #[cfg(feature = "testing-hooks")]
    fn testing_evaluate_hit_test(
        &self,
        bounds: Bounds<Pixels>,
        hitbox_id: Option<HitboxId>,
    ) -> (bool, Option<String>) {
        if bounds.is_empty() {
            return (false, None);
        }
        let center = bounds.center();
        let hit_test = self.rendered_frame.hit_test(center);
        let active_ids = &hit_test.ids[..hit_test.hover_hitbox_count];

        if let Some(target_hitbox) = hitbox_id {
            if active_ids.contains(&target_hitbox) {
                return (true, None);
            }
            let blocker = active_ids.iter().find_map(|id| {
                self.rendered_frame
                    .testing_hitbox_ids
                    .get(id)
                    .cloned()
                    .or_else(|| Some(format!("hitbox-{}", id.0)))
            });
            return (false, blocker);
        }

        // Для узлов без собственного hitbox проверяем, не перехватывает ли центр блокирующий слой.
        if let Some(occluder) = active_ids.iter().find_map(|id| {
            let hitbox = self.rendered_frame.hitboxes.iter().find(|h| h.id == *id)?;
            if hitbox.behavior != HitboxBehavior::Normal {
                Some(
                    self.rendered_frame
                        .testing_hitbox_ids
                        .get(id)
                        .cloned()
                        .unwrap_or_else(|| format!("hitbox-{}", id.0)),
                )
            } else {
                None
            }
        }) {
            return (false, Some(occluder));
        }

        (true, None)
    }
}

// #[derive(Clone, Copy, Eq, PartialEq, Hash)]
slotmap::new_key_type! {
    /// A unique identifier for a window.
    pub struct WindowId;
}

impl WindowId {
    /// Converts this window ID to a `u64`.
    pub fn as_u64(&self) -> u64 {
        self.0.as_ffi()
    }
}

impl From<u64> for WindowId {
    fn from(value: u64) -> Self {
        WindowId(slotmap::KeyData::from_ffi(value))
    }
}

/// A handle to a window with a specific root view type.
/// Note that this does not keep the window alive on its own.
#[derive(Deref, DerefMut)]
pub struct WindowHandle<V> {
    #[deref]
    #[deref_mut]
    pub(crate) any_handle: AnyWindowHandle,
    state_type: PhantomData<fn(V) -> V>,
}

impl<V> Debug for WindowHandle<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowHandle")
            .field("any_handle", &self.any_handle.id.as_u64())
            .finish()
    }
}

impl<V: 'static + Render> WindowHandle<V> {
    /// Creates a new handle from a window ID.
    /// This does not check if the root type of the window is `V`.
    pub fn new(id: WindowId) -> Self {
        WindowHandle {
            any_handle: AnyWindowHandle {
                id,
                state_type: TypeId::of::<V>(),
            },
            state_type: PhantomData,
        }
    }

    /// Get the root view out of this window.
    ///
    /// This will fail if the window is closed or if the root view's type does not match `V`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn root<C>(&self, cx: &mut C) -> Result<Entity<V>>
    where
        C: AppContext,
    {
        crate::Flatten::flatten(cx.update_window(self.any_handle, |root_view, _, _| {
            root_view
                .downcast::<V>()
                .map_err(|_| anyhow!("the type of the window's root view has changed"))
        }))
    }

    /// Updates the root view of this window.
    ///
    /// This will fail if the window has been closed or if the root view's type does not match
    pub fn update<C, R>(
        &self,
        cx: &mut C,
        update: impl FnOnce(&mut V, &mut Window, &mut Context<V>) -> R,
    ) -> Result<R>
    where
        C: AppContext,
    {
        cx.update_window(self.any_handle, |root_view, window, cx| {
            let view = root_view
                .downcast::<V>()
                .map_err(|_| anyhow!("the type of the window's root view has changed"))?;

            Ok(view.update(cx, |view, cx| update(view, window, cx)))
        })?
    }

    /// Read the root view out of this window.
    ///
    /// This will fail if the window is closed or if the root view's type does not match `V`.
    pub fn read<'a>(&self, cx: &'a App) -> Result<&'a V> {
        let x = cx
            .windows
            .get(self.id)
            .and_then(|window| {
                window
                    .as_deref()
                    .and_then(|window| window.root.clone())
                    .map(|root_view| root_view.downcast::<V>())
            })
            .context("window not found")?
            .map_err(|_| anyhow!("the type of the window's root view has changed"))?;

        Ok(x.read(cx))
    }

    /// Read the root view out of this window, with a callback
    ///
    /// This will fail if the window is closed or if the root view's type does not match `V`.
    pub fn read_with<C, R>(&self, cx: &C, read_with: impl FnOnce(&V, &App) -> R) -> Result<R>
    where
        C: AppContext,
    {
        cx.read_window(self, |root_view, cx| read_with(root_view.read(cx), cx))
    }

    /// Read the root view pointer off of this window.
    ///
    /// This will fail if the window is closed or if the root view's type does not match `V`.
    pub fn entity<C>(&self, cx: &C) -> Result<Entity<V>>
    where
        C: AppContext,
    {
        cx.read_window(self, |root_view, _cx| root_view)
    }

    /// Check if this window is 'active'.
    ///
    /// Will return `None` if the window is closed or currently
    /// borrowed.
    pub fn is_active(&self, cx: &mut App) -> Option<bool> {
        cx.update_window(self.any_handle, |_, window, _| window.is_window_active())
            .ok()
    }
}

impl<V> Copy for WindowHandle<V> {}

impl<V> Clone for WindowHandle<V> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<V> PartialEq for WindowHandle<V> {
    fn eq(&self, other: &Self) -> bool {
        self.any_handle == other.any_handle
    }
}

impl<V> Eq for WindowHandle<V> {}

impl<V> Hash for WindowHandle<V> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.any_handle.hash(state);
    }
}

impl<V: 'static> From<WindowHandle<V>> for AnyWindowHandle {
    fn from(val: WindowHandle<V>) -> Self {
        val.any_handle
    }
}

/// A handle to a window with any root view type, which can be downcast to a window with a specific root view type.
#[derive(Copy, Clone, PartialEq, Eq, Hash)]
pub struct AnyWindowHandle {
    pub(crate) id: WindowId,
    state_type: TypeId,
}

impl AnyWindowHandle {
    /// Get the ID of this window.
    pub fn window_id(&self) -> WindowId {
        self.id
    }

    /// Attempt to convert this handle to a window handle with a specific root view type.
    /// If the types do not match, this will return `None`.
    pub fn downcast<T: 'static>(&self) -> Option<WindowHandle<T>> {
        if TypeId::of::<T>() == self.state_type {
            Some(WindowHandle {
                any_handle: *self,
                state_type: PhantomData,
            })
        } else {
            None
        }
    }

    /// Updates the state of the root view of this window.
    ///
    /// This will fail if the window has been closed.
    pub fn update<C, R>(
        self,
        cx: &mut C,
        update: impl FnOnce(AnyView, &mut Window, &mut App) -> R,
    ) -> Result<R>
    where
        C: AppContext,
    {
        cx.update_window(self, update)
    }

    /// Read the state of the root view of this window.
    ///
    /// This will fail if the window has been closed.
    pub fn read<T, C, R>(self, cx: &C, read: impl FnOnce(Entity<T>, &App) -> R) -> Result<R>
    where
        C: AppContext,
        T: 'static,
    {
        let view = self
            .downcast::<T>()
            .context("the type of the window's root view has changed")?;

        cx.read_window(&view, read)
    }
}

impl HasWindowHandle for Window {
    fn window_handle(&self) -> Result<raw_window_handle::WindowHandle<'_>, HandleError> {
        self.platform_window.window_handle()
    }
}

impl HasDisplayHandle for Window {
    fn display_handle(
        &self,
    ) -> std::result::Result<raw_window_handle::DisplayHandle<'_>, HandleError> {
        self.platform_window.display_handle()
    }
}

/// An identifier for an [`Element`].
///
/// Can be constructed with a string, a number, or both, as well
/// as other internal representations.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum ElementId {
    /// The ID of a View element
    View(EntityId),
    /// An integer ID.
    Integer(u64),
    /// A string based ID.
    Name(SharedString),
    /// A UUID.
    Uuid(Uuid),
    /// An ID that's equated with a focus handle.
    FocusHandle(FocusId),
    /// A combination of a name and an integer.
    NamedInteger(SharedString, u64),
    /// A path.
    Path(Arc<std::path::Path>),
    /// A code location.
    CodeLocation(core::panic::Location<'static>),
    /// A labeled child of an element.
    NamedChild(Arc<ElementId>, SharedString),
}

impl ElementId {
    /// Constructs an `ElementId::NamedInteger` from a name and `usize`.
    pub fn named_usize(name: impl Into<SharedString>, integer: usize) -> ElementId {
        Self::NamedInteger(name.into(), integer as u64)
    }
}

impl Display for ElementId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ElementId::View(entity_id) => write!(f, "view-{}", entity_id)?,
            ElementId::Integer(ix) => write!(f, "{}", ix)?,
            ElementId::Name(name) => write!(f, "{}", name)?,
            ElementId::FocusHandle(_) => write!(f, "FocusHandle")?,
            ElementId::NamedInteger(s, i) => write!(f, "{}-{}", s, i)?,
            ElementId::Uuid(uuid) => write!(f, "{}", uuid)?,
            ElementId::Path(path) => write!(f, "{}", path.display())?,
            ElementId::CodeLocation(location) => write!(f, "{}", location)?,
            ElementId::NamedChild(id, name) => write!(f, "{}-{}", id, name)?,
        }

        Ok(())
    }
}

impl TryInto<SharedString> for ElementId {
    type Error = anyhow::Error;

    fn try_into(self) -> anyhow::Result<SharedString> {
        if let ElementId::Name(name) = self {
            Ok(name)
        } else {
            anyhow::bail!("element id is not string")
        }
    }
}

impl From<usize> for ElementId {
    fn from(id: usize) -> Self {
        ElementId::Integer(id as u64)
    }
}

impl From<i32> for ElementId {
    fn from(id: i32) -> Self {
        Self::Integer(id as u64)
    }
}

impl From<SharedString> for ElementId {
    fn from(name: SharedString) -> Self {
        ElementId::Name(name)
    }
}

impl From<String> for ElementId {
    fn from(name: String) -> Self {
        ElementId::Name(name.into())
    }
}

impl From<Arc<str>> for ElementId {
    fn from(name: Arc<str>) -> Self {
        ElementId::Name(name.into())
    }
}

impl From<Arc<std::path::Path>> for ElementId {
    fn from(path: Arc<std::path::Path>) -> Self {
        ElementId::Path(path)
    }
}

impl From<&'static str> for ElementId {
    fn from(name: &'static str) -> Self {
        ElementId::Name(name.into())
    }
}

impl<'a> From<&'a FocusHandle> for ElementId {
    fn from(handle: &'a FocusHandle) -> Self {
        ElementId::FocusHandle(handle.id)
    }
}

impl From<(&'static str, EntityId)> for ElementId {
    fn from((name, id): (&'static str, EntityId)) -> Self {
        ElementId::NamedInteger(name.into(), id.as_u64())
    }
}

impl From<(&'static str, usize)> for ElementId {
    fn from((name, id): (&'static str, usize)) -> Self {
        ElementId::NamedInteger(name.into(), id as u64)
    }
}

impl From<(SharedString, usize)> for ElementId {
    fn from((name, id): (SharedString, usize)) -> Self {
        ElementId::NamedInteger(name, id as u64)
    }
}

impl From<(&'static str, u64)> for ElementId {
    fn from((name, id): (&'static str, u64)) -> Self {
        ElementId::NamedInteger(name.into(), id)
    }
}

impl From<Uuid> for ElementId {
    fn from(value: Uuid) -> Self {
        Self::Uuid(value)
    }
}

impl From<(&'static str, u32)> for ElementId {
    fn from((name, id): (&'static str, u32)) -> Self {
        ElementId::NamedInteger(name.into(), id.into())
    }
}

impl<T: Into<SharedString>> From<(ElementId, T)> for ElementId {
    fn from((id, name): (ElementId, T)) -> Self {
        ElementId::NamedChild(Arc::new(id), name.into())
    }
}

impl From<&'static core::panic::Location<'static>> for ElementId {
    fn from(location: &'static core::panic::Location<'static>) -> Self {
        ElementId::CodeLocation(*location)
    }
}

/// A rectangle to be rendered in the window at the given position and size.
/// Passed as an argument [`Window::paint_quad`].
#[derive(Clone)]
pub struct PaintQuad {
    /// The bounds of the quad within the window.
    pub bounds: Bounds<Pixels>,
    /// The radii of the quad's corners.
    pub corner_radii: Corners<Pixels>,
    /// The background color of the quad.
    pub background: Background,
    /// The widths of the quad's borders.
    pub border_widths: Edges<Pixels>,
    /// The color of the quad's borders.
    pub border_color: Hsla,
    /// The style of the quad's borders.
    pub border_style: BorderStyle,
}

impl PaintQuad {
    /// Sets the corner radii of the quad.
    pub fn corner_radii(self, corner_radii: impl Into<Corners<Pixels>>) -> Self {
        PaintQuad {
            corner_radii: corner_radii.into(),
            ..self
        }
    }

    /// Sets the border widths of the quad.
    pub fn border_widths(self, border_widths: impl Into<Edges<Pixels>>) -> Self {
        PaintQuad {
            border_widths: border_widths.into(),
            ..self
        }
    }

    /// Sets the border color of the quad.
    pub fn border_color(self, border_color: impl Into<Hsla>) -> Self {
        PaintQuad {
            border_color: border_color.into(),
            ..self
        }
    }

    /// Sets the background color of the quad.
    pub fn background(self, background: impl Into<Background>) -> Self {
        PaintQuad {
            background: background.into(),
            ..self
        }
    }
}

/// Creates a quad with the given parameters.
pub fn quad(
    bounds: Bounds<Pixels>,
    corner_radii: impl Into<Corners<Pixels>>,
    background: impl Into<Background>,
    border_widths: impl Into<Edges<Pixels>>,
    border_color: impl Into<Hsla>,
    border_style: BorderStyle,
) -> PaintQuad {
    PaintQuad {
        bounds,
        corner_radii: corner_radii.into(),
        background: background.into(),
        border_widths: border_widths.into(),
        border_color: border_color.into(),
        border_style,
    }
}

/// Creates a filled quad with the given bounds and background color.
pub fn fill(bounds: impl Into<Bounds<Pixels>>, background: impl Into<Background>) -> PaintQuad {
    PaintQuad {
        bounds: bounds.into(),
        corner_radii: (0.).into(),
        background: background.into(),
        border_widths: (0.).into(),
        border_color: transparent_black(),
        border_style: BorderStyle::default(),
    }
}

/// Creates a rectangle outline with the given bounds, border color, and a 1px border width
pub fn outline(
    bounds: impl Into<Bounds<Pixels>>,
    border_color: impl Into<Hsla>,
    border_style: BorderStyle,
) -> PaintQuad {
    PaintQuad {
        bounds: bounds.into(),
        corner_radii: (0.).into(),
        background: transparent_black().into(),
        border_widths: (1.).into(),
        border_color: border_color.into(),
        border_style,
    }
}

// Нормализованные координаты сохраняют дробные тексели на границе кадрирования.
fn image_region(
    frame: Bounds<Pixels>,
    raster: Bounds<Pixels>,
) -> Option<(Bounds<Pixels>, Bounds<f32>)> {
    let visible = frame.intersect(&raster);
    if !(visible.size.width > px(0.)
        && visible.size.height > px(0.)
        && raster.size.width > px(0.)
        && raster.size.height > px(0.))
    {
        return None;
    }
    let start = visible.origin - raster.origin;
    let texture_region = Bounds::new(
        point(start.x / raster.size.width, start.y / raster.size.height),
        size(
            visible.size.width / raster.size.width,
            visible.size.height / raster.size.height,
        ),
    );
    Some((visible, texture_region))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        self as gpui, AtlasTextureId, AtlasTextureKind, AtlasTile, BoxShadow, DevicePixels,
        Drawable, IntoElement, MonochromeSprite, ParentElement, PrimitiveBatch, Styled,
        TestAppContext, TileId, VisualTestContext, canvas, div, hsla, px,
    };

    #[test]
    fn image_cover_samples_fractional_texels_in_the_visible_frame() {
        let rect = |x, y, w, h| Bounds::new(point(px(x), px(y)), size(px(w), px(h)));
        let frame = rect(0., 0., 1., 1.);
        for (raster, expected) in [
            (frame, Bounds::new(point(0., 0.), size(1., 1.))),
            (
                rect(-1.5, 0., 4., 1.),
                Bounds::new(point(0.375, 0.), size(0.25, 1.)),
            ),
            (
                rect(0., -1.5, 1., 4.),
                Bounds::new(point(0., 0.375), size(1., 0.25)),
            ),
        ] {
            assert_eq!(image_region(frame, raster), Some((frame, expected)));
        }
        let contained = rect(0.25, 0., 0.5, 1.);
        assert_eq!(
            image_region(frame, contained),
            Some((contained, Bounds::new(point(0., 0.), size(1., 1.))))
        );
        assert!(image_region(frame, rect(2., 0., 1., 1.)).is_none());
        assert!(image_region(frame, rect(0., 0., 0., 1.)).is_none());
        assert!(image_region(rect(0., 0., 1., 0.), frame).is_none());
    }

    /// Перекрывающиеся слои цвета и треугольников, часть вершин которых лежит за маской.
    /// Координаты кратны четверти пикселя: на них `Bounds::union` в `push_triangle` не
    /// накапливает ошибку округления, и границы обоих путей совпадают побитово.
    fn layers() -> Vec<(Hsla, Vec<Point<Pixels>>)> {
        let red = hsla(0.0, 0.8, 0.5, 1.0);
        let blue = hsla(0.6, 0.7, 0.4, 0.75);
        vec![
            (
                red,
                vec![
                    point(px(-4.25), px(10.5)),
                    point(px(30.75), px(12.0)),
                    point(px(8.5), px(41.25)),
                    point(px(20.0), px(20.0)),
                    point(px(150.5), px(25.75)),
                    point(px(60.25), px(90.0)),
                ],
            ),
            (
                blue,
                vec![
                    point(px(12.0), px(8.25)),
                    point(px(70.5), px(30.0)),
                    point(px(15.75), px(55.5)),
                ],
            ),
            (
                red,
                vec![
                    point(px(40.0), px(16.0)),
                    point(px(52.25), px(64.5)),
                    point(px(5.5), px(33.75)),
                ],
            ),
        ]
    }

    /// Фигуры, которые `paint` вывел в сцену следующего кадра для слоёв [`layers`] под маской
    /// и прозрачностью элемента.
    fn painted_paths(
        window: &mut Window,
        paint: impl Fn(&mut Window, &[Point<Pixels>], Hsla),
    ) -> Vec<Path<ScaledPixels>> {
        window.next_frame.scene.clear();
        window.invalidator.set_phase(DrawPhase::Paint);
        window.element_opacity = 0.5;
        let mask = ContentMask {
            bounds: Bounds::new(point(px(2.5), px(4.0)), size(px(120.0), px(70.25))),
        };
        window.with_content_mask(Some(mask), |window| {
            for (color, vertices) in layers() {
                paint(window, &vertices, color);
            }
        });
        window.element_opacity = 1.0;
        window.invalidator.set_phase(DrawPhase::None);
        window.next_frame.scene.paths.clone()
    }

    #[gpui::test]
    fn paint_triangles_matches_paint_path(cx: &mut TestAppContext) {
        let window_cx = cx.add_empty_window();
        window_cx.update(|window, _| {
            let expected = painted_paths(window, |window, vertices, color| {
                let filled = point(0., 1.);
                let mut path = Path::new(vertices[0]);
                for triangle in vertices.chunks_exact(3) {
                    path.push_triangle(
                        (triangle[0], triangle[1], triangle[2]),
                        (filled, filled, filled),
                    );
                }
                window.paint_path(path, color);
            });
            let actual = painted_paths(window, |window, vertices, color| {
                window.paint_triangles(vertices, color)
            });

            assert_eq!(window.scale_factor(), 2.0);
            assert_eq!(expected.len(), 3);
            assert!(
                expected
                    .windows(2)
                    .all(|pair| pair[0].order < pair[1].order)
            );
            assert!(expected[0].bounds.origin.x < expected[0].content_mask.bounds.origin.x);
            pretty_assertions::assert_eq!(format!("{actual:#?}"), format!("{expected:#?}"));
        });
    }

    #[gpui::test]
    fn paint_triangles_without_triangles_paints_nothing(cx: &mut TestAppContext) {
        let window_cx = cx.add_empty_window();
        window_cx.update(|window, _| {
            let paths = painted_paths(window, |window, _, color| {
                window.paint_triangles(&[], color)
            });
            assert!(paths.is_empty());
        });
    }

    /// Сторона тестового глифа в логических пикселях.
    const TEST_GLYPH: f32 = 20.;

    /// Рисует квадратный «глиф» `bounds` так же, как строка текста: монохромный спрайт с
    /// текущими маской и преобразованием внутри `paint_layer` рамки строки. Тестовая
    /// платформа не растеризует шрифты, поэтому спрайт вставляется напрямую.
    fn paint_test_glyph(window: &mut Window, bounds: Bounds<Pixels>) {
        window.paint_layer(bounds, |window| {
            let scale_factor = window.scale_factor();
            let sprite = MonochromeSprite {
                order: 0,
                pad: 0,
                bounds: bounds.scale(scale_factor),
                content_mask: window.content_mask().scale(scale_factor),
                color: crate::black(),
                tile: AtlasTile {
                    texture_id: AtlasTextureId {
                        index: 0,
                        kind: AtlasTextureKind::Monochrome,
                    },
                    tile_id: TileId(0),
                    padding: 0,
                    bounds: Bounds::new(
                        point(DevicePixels(0), DevicePixels(0)),
                        size(DevicePixels(40), DevicePixels(40)),
                    ),
                },
                transformation: window.element_transform(),
            };
            window.next_frame.scene.insert_primitive(sprite);
        });
    }

    /// Абсолютно размещённый тестовый глиф с левым верхним углом `(x, y)` в координатах
    /// родителя до преобразования.
    fn test_glyph(x: f32, y: f32) -> impl IntoElement {
        div()
            .absolute()
            .left(px(x))
            .top(px(y))
            .w(px(TEST_GLYPH))
            .h(px(TEST_GLYPH))
            .child(
                canvas(
                    |_, _, _| (),
                    |bounds, (), window, _| paint_test_glyph(window, bounds),
                )
                .size_full(),
            )
    }

    /// Раскладывает и рисует `root` в сцену следующего кадра, как кадр окна, и передаёт
    /// готовую сцену в `inspect`.
    fn inspect_painted_scene<R>(
        cx: &mut VisualTestContext,
        root: impl IntoElement,
        inspect: impl FnOnce(&Scene) -> R,
    ) -> R {
        cx.update(|window, cx| {
            window.next_frame.scene.clear();
            let viewport = window.viewport_size();
            let mut element = Drawable::new(root.into_any_element());
            window.invalidator.set_phase(DrawPhase::Prepaint);
            element.layout_as_root(viewport.into(), window, cx);
            window.with_absolute_element_offset(Point::default(), |window| {
                element.prepaint(window, cx)
            });
            window.invalidator.set_phase(DrawPhase::Paint);
            element.paint(window, cx);
            window.invalidator.set_phase(DrawPhase::None);
            window.next_frame.scene.finish();
            let result = inspect(&window.next_frame.scene);
            window.next_frame.scene.clear();
            result
        })
    }

    /// Левые верхние углы (в логических пикселях до преобразования) глифов, которые
    /// рисуются после квада с рамкой `cover`, то есть видны поверх него.
    fn glyphs_drawn_over(scene: &Scene, cover: Bounds<ScaledPixels>) -> Vec<(f32, f32)> {
        let mut cover_drawn = false;
        let mut glyphs = Vec::new();
        for batch in scene.batches() {
            match batch {
                PrimitiveBatch::Quads(quads) => {
                    cover_drawn |= quads.iter().any(|quad| quad.bounds == cover);
                }
                PrimitiveBatch::MonochromeSprites { sprites, .. } if cover_drawn => {
                    glyphs.extend(sprites.iter().map(|sprite| {
                        (sprite.bounds.origin.x.0 / 2., sprite.bounds.origin.y.0 / 2.)
                    }));
                }
                _ => {}
            }
        }
        glyphs.sort_by(|a, b| a.partial_cmp(b).unwrap());
        glyphs
    }

    /// Карточка Chora на масштабе камеры 0,6: внешний блок в размерах холста с `.scale(zoom)`
    /// и обводкой тенью, внутри непрозрачное тело с `overflow_hidden` и текстом. Глифы в
    /// нижней и правой частях лежат дальше 0,6 × экранного размера карточки от её края.
    #[gpui::test]
    fn glyphs_of_scaled_card_are_drawn_over_its_background(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let (left, top, width, height, zoom) = (100., 50., 560., 480., 0.6);
        let glyphs = [(10., 10.), (10., 400.), (500., 10.), (500., 400.)];
        // Нижний и правый глифы дальше экранного размера карточки от её края до
        // преобразования, но внутри карточки на экране.
        assert!(400. > height * zoom && 400. + TEST_GLYPH < height);
        assert!(500. > width * zoom && 500. + TEST_GLYPH < width);

        let body = glyphs.iter().fold(
            div().size_full().overflow_hidden().bg(crate::white()),
            |body, &(x, y)| body.child(test_glyph(x, y)),
        );
        let card = div()
            .absolute()
            .left(px(left))
            .top(px(top))
            .w(px(width))
            .h(px(height))
            .scale(zoom)
            .shadow(vec![BoxShadow {
                color: crate::black(),
                offset: point(px(0.), px(0.)),
                blur_radius: px(0.),
                spread_radius: px(1.),
            }])
            .child(body);
        let root = div().size_full().bg(hsla(0., 0., 0.9, 1.)).child(card);

        let card_bounds = Bounds::new(point(px(left), px(top)), size(px(width), px(height)));
        let visible = inspect_painted_scene(cx, root, |scene| {
            assert_eq!(scene.monochrome_sprites.len(), glyphs.len());
            glyphs_drawn_over(scene, card_bounds.scale(2.))
        });
        let expected: Vec<_> = glyphs.iter().map(|&(x, y)| (left + x, top + y)).collect();
        assert_eq!(visible, expected);
    }

    /// Отсечение по маске окна идёт по рамке глифа на экране: глиф, частично заходящий за
    /// край, остаётся целиком (дорезает шейдер попиксельно), глиф целиком за краем
    /// отбрасывается, даже если до преобразования он внутри окна, и наоборот.
    #[gpui::test]
    fn scaled_glyphs_are_clipped_by_screen_bounds_at_viewport_edges(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let viewport = cx.update(|window, _| window.viewport_size());
        let zoom = 0.6;
        let glyph = zoom * TEST_GLYPH;
        let right_left = f32::from(viewport.width) - 220.;
        let left_left = -400.;
        let bottom_top = f32::from(viewport.height) - 220.;
        // Смещения глифов внутри масштабированного блока до преобразования.
        let right_inside = 300.; // до преобразования за окном, на экране внутри
        let right_partial = 360.; // на экране заходит за правый край
        let right_outside = 400.; // на экране целиком за правым краем
        let left_outside = 500.; // до преобразования в окне, на экране левее него
        let left_partial = 660.; // на экране заходит за левый край
        let bottom_partial = 360.; // на экране заходит за нижний край
        let screen_x = |left: f32, offset: f32| left + zoom * offset;
        assert!(right_left + right_inside > f32::from(viewport.width));
        assert!(screen_x(right_left, right_inside) + glyph < f32::from(viewport.width));
        assert!(screen_x(right_left, right_partial) < f32::from(viewport.width));
        assert!(screen_x(right_left, right_partial) + glyph > f32::from(viewport.width));
        assert!(screen_x(right_left, right_outside) > f32::from(viewport.width));
        assert!(left_left + left_outside > 0.);
        assert!(screen_x(left_left, left_outside) + glyph < 0.);
        assert!(screen_x(left_left, left_partial) < 0.);
        assert!(screen_x(left_left, left_partial) + glyph > 0.);
        assert!(bottom_top + zoom * bottom_partial < f32::from(viewport.height));
        assert!(bottom_top + zoom * bottom_partial + glyph > f32::from(viewport.height));

        let scaled_block = |left: f32, top: f32, glyphs: &[(f32, f32)]| {
            glyphs.iter().fold(
                div()
                    .absolute()
                    .left(px(left))
                    .top(px(top))
                    .w(px(800.))
                    .h(px(400.))
                    .scale(zoom),
                |block, &(x, y)| block.child(test_glyph(x, y)),
            )
        };
        let root = div()
            .size_full()
            .child(scaled_block(
                right_left,
                100.,
                &[(right_inside, 0.), (right_partial, 0.), (right_outside, 0.)],
            ))
            .child(scaled_block(
                left_left,
                200.,
                &[(left_outside, 0.), (left_partial, 0.)],
            ))
            .child(scaled_block(100., bottom_top, &[(0., bottom_partial)]));

        let mut kept = inspect_painted_scene(cx, root, |scene| {
            scene
                .monochrome_sprites
                .iter()
                .map(|sprite| (sprite.bounds.origin.x.0 / 2., sprite.bounds.origin.y.0 / 2.))
                .collect::<Vec<_>>()
        });
        kept.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let mut expected = vec![
            (right_left + right_inside, 100.),
            (right_left + right_partial, 100.),
            (left_left + left_partial, 200.),
            (100., bottom_top + bottom_partial),
        ];
        expected.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(kept, expected);
    }

    #[cfg(feature = "testing-hooks")]
    #[gpui::test]
    fn testing_frame_snapshot_detects_occlusion_via_real_hit_test(cx: &mut TestAppContext) {
        struct OverlayView {
            show_overlay: bool,
        }

        impl Render for OverlayView {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div()
                    .size_full()
                    .child(
                        div()
                            .id("target-btn")
                            .debug_selector(|| "target-btn".to_string())
                            .absolute()
                            .left(px(40.))
                            .top(px(40.))
                            .w(px(120.))
                            .h(px(40.)),
                    )
                    .when(self.show_overlay, |this| {
                        this.child(
                            div()
                                .id("modal-overlay")
                                .debug_selector(|| "modal-overlay".to_string())
                                .occlude()
                                .absolute()
                                .left(px(0.))
                                .top(px(0.))
                                .w(px(400.))
                                .h(px(300.)),
                        )
                    })
            }
        }

        let (view, cx) = cx.add_window_view(|_, _| OverlayView {
            show_overlay: false,
        });

        // Без перекрытия целевая кнопка получает ввод (`receives_input == true`).
        cx.update(|window, cx| {
            let first_frame = window.testing_draw_now(cx);
            assert!(first_frame >= 1);
            let snapshot = window.testing_frame_snapshot();
            let target = snapshot
                .nodes
                .iter()
                .find(|node| node.stable_id == "target-btn")
                .expect("target-btn should appear in snapshot");
            assert!(target.visible);
            assert!(target.receives_input);
            assert_eq!(target.covered_by, None);
        });

        // С оверлеем `occlude()` поверх целевой кнопки `hit_test` обязан пометить её перекрытой.
        view.update(cx, |state, cx| {
            state.show_overlay = true;
            cx.notify();
        });
        cx.update(|window, cx| {
            let second_frame = window.testing_draw_now(cx);
            assert!(second_frame >= 2);
            let snapshot = window.testing_frame_snapshot();
            let target = snapshot
                .nodes
                .iter()
                .find(|node| node.stable_id == "target-btn")
                .expect("target-btn must be in snapshot");
            assert!(
                !target.receives_input,
                "occluded button must not report receives_input"
            );
            assert_eq!(target.covered_by.as_deref(), Some("modal-overlay"));
        });
    }

    #[cfg(feature = "testing-hooks")]
    #[gpui::test]
    fn testing_frame_snapshot_merges_debug_selector_and_accessibility_with_hitbox(
        cx: &mut TestAppContext,
    ) {
        struct CombinedView {
            show_overlay: bool,
        }

        impl Render for CombinedView {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                let mut button_node = accesskit::Node::new(accesskit::Role::Button);
                button_node.set_label("Сохранить");
                div()
                    .size_full()
                    .child(
                        div()
                            .id("save-btn")
                            .debug_selector(|| "toolbar.save".to_string())
                            .accessibility(button_node)
                            .absolute()
                            .left(px(40.))
                            .top(px(40.))
                            .w(px(120.))
                            .h(px(32.)),
                    )
                    .when(self.show_overlay, |this| {
                        this.child(
                            div()
                                .id("blocking-modal")
                                .debug_selector(|| "modal.blocker".to_string())
                                .occlude()
                                .absolute()
                                .left(px(0.))
                                .top(px(0.))
                                .w(px(400.))
                                .h(px(300.)),
                        )
                    })
            }
        }

        let (view, cx) = cx.add_window_view(|_, _| CombinedView {
            show_overlay: false,
        });

        cx.update(|window, cx| {
            window.testing_draw_now(cx);
            let snapshot = window.testing_frame_snapshot();
            let matching: Vec<_> = snapshot
                .nodes
                .iter()
                .filter(|node| node.stable_id == "toolbar.save")
                .collect();
            assert_eq!(
                matching.len(),
                1,
                "debug_selector + accessibility must emit a single unified node"
            );
            assert_eq!(
                snapshot.nodes.len(),
                1,
                "semantic element must not duplicate as separate GlobalElementId node"
            );
            let node = matching[0];
            assert_eq!(node.role, "button");
            assert_eq!(node.label.as_deref(), Some("Сохранить"));
            assert!(node.hitbox_id.is_some());
            assert!(node.visible);
            assert!(!node.clipped);
            assert!(node.receives_input);
            assert_eq!(node.covered_by, None);
        });

        view.update(cx, |state, cx| {
            state.show_overlay = true;
            cx.notify();
        });
        cx.update(|window, cx| {
            window.testing_draw_now(cx);
            let snapshot = window.testing_frame_snapshot();
            let node = snapshot
                .nodes
                .iter()
                .find(|node| node.stable_id == "toolbar.save")
                .expect("toolbar.save must remain in snapshot");
            assert!(node.hitbox_id.is_some());
            assert!(!node.receives_input);
            assert_eq!(node.covered_by.as_deref(), Some("modal.blocker"));
        });
    }

    #[cfg(feature = "testing-hooks")]
    #[gpui::test]
    fn testing_frame_snapshot_reports_clipped_and_unclipped_bounds(cx: &mut TestAppContext) {
        struct ClipView;

        impl Render for ClipView {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                let mut child_node = accesskit::Node::new(accesskit::Role::Button);
                child_node.set_label("Обрезанная кнопка");
                let mut container_node = accesskit::Node::new(accesskit::Role::Group);
                container_node.set_label("Контейнер");

                div()
                    .size_full()
                    .child(
                        div()
                            .id("clip-container")
                            .debug_selector(|| "clip.container".to_string())
                            .accessibility(container_node)
                            .overflow_hidden()
                            .border_1()
                            .border_color(crate::red())
                            .absolute()
                            .left(px(20.))
                            .top(px(20.))
                            .w(px(100.))
                            .h(px(60.))
                            .child(
                                div()
                                    .id("clipped-semantic")
                                    .debug_selector(|| "clip.semantic".to_string())
                                    .accessibility(child_node)
                                    .absolute()
                                    .left(px(0.))
                                    .top(px(0.))
                                    .w(px(200.))
                                    .h(px(30.)),
                            )
                            .child(
                                div()
                                    .id("clipped-debug")
                                    .debug_selector(|| "clip.debug".to_string())
                                    .absolute()
                                    .left(px(0.))
                                    .top(px(32.))
                                    .w(px(200.))
                                    .h(px(20.)),
                            ),
                    )
                    .child(
                        div()
                            .id("unclipped-btn")
                            .debug_selector(|| "clip.unclipped".to_string())
                            .absolute()
                            .left(px(200.))
                            .top(px(20.))
                            .w(px(80.))
                            .h(px(30.)),
                    )
            }
        }

        let (_view, cx) = cx.add_window_view(|_, _| ClipView);
        cx.update(|window, cx| {
            window.testing_draw_now(cx);
            let snapshot = window.testing_frame_snapshot();

            let container = snapshot
                .nodes
                .iter()
                .find(|node| node.stable_id == "clip.container")
                .expect("clip.container must exist");
            assert!(
                !container.clipped,
                "bordered overflow_hidden container must not be falsely clipped by its own border"
            );

            let semantic = snapshot
                .nodes
                .iter()
                .find(|node| node.stable_id == "clip.semantic")
                .expect("clip.semantic must exist");
            assert!(
                semantic.clipped,
                "overflowing semantic child must be clipped"
            );
            assert!(semantic.visible);
            assert!(semantic.bounds.size.width < semantic.raw_bounds.size.width);
            assert_eq!(semantic.parent_id.as_deref(), Some("clip.container"));

            let debug_only = snapshot
                .nodes
                .iter()
                .find(|node| node.stable_id == "clip.debug")
                .expect("clip.debug must exist");
            assert!(
                debug_only.clipped,
                "overflowing debug_selector child must be clipped"
            );
            assert!(debug_only.bounds.size.width < debug_only.raw_bounds.size.width);

            let unclipped = snapshot
                .nodes
                .iter()
                .find(|node| node.stable_id == "clip.unclipped")
                .expect("clip.unclipped must exist");
            assert!(!unclipped.clipped);
            assert_eq!(unclipped.bounds, unclipped.raw_bounds);
        });
    }

    #[cfg(feature = "testing-hooks")]
    #[gpui::test]
    fn testing_is_dirty_accounts_for_next_frame_callbacks(cx: &mut TestAppContext) {
        struct StaticView;

        impl Render for StaticView {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div().size_full()
            }
        }

        let (_view, cx) = cx.add_window_view(|_, _| StaticView);
        cx.update(|window, cx| {
            window.testing_draw_now(cx);
            assert!(!window.testing_is_dirty());

            let callback_ran = Rc::new(Cell::new(false));
            let callback_ran_clone = callback_ran.clone();
            window.on_next_frame(move |_window, _cx| {
                callback_ran_clone.set(true);
            });

            assert!(
                window.testing_is_dirty(),
                "window must remain dirty while on_next_frame callbacks are queued"
            );

            window.testing_draw_now(cx);
            assert!(callback_ran.get());
            assert!(
                !window.testing_is_dirty(),
                "window must settle once queued on_next_frame callbacks are drained"
            );
        });
    }

    #[cfg(feature = "testing-hooks")]
    #[gpui::test]
    fn testing_frame_snapshot_exports_accesskit_attributes_focus_and_tab_order(
        cx: &mut TestAppContext,
    ) {
        struct RichA11yView {
            parent_focus: FocusHandle,
            first_focus: FocusHandle,
            second_focus: FocusHandle,
            error_node_id: Option<accesskit::NodeId>,
            clicked_count: Rc<Cell<usize>>,
        }

        impl Render for RichA11yView {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                let mut error_node = accesskit::Node::new(accesskit::Role::Alert);
                error_node.set_label("Invalid value");

                let mut first_node = accesskit::Node::new(accesskit::Role::TextInput);
                first_node.set_label("Title");
                first_node.set_value("Draft");
                first_node.set_placeholder("Enter title");
                first_node.set_numeric_value(42.5);
                first_node.set_toggled(accesskit::Toggled::True);
                first_node.set_expanded(true);
                first_node.set_selected(false);
                first_node.set_level(2);
                first_node.add_action(accesskit::Action::Click);
                first_node.add_action(accesskit::Action::SetValue);
                if let Some(error_node_id) = self.error_node_id {
                    first_node.set_error_message(error_node_id);
                }

                let mut second_node = accesskit::Node::new(accesskit::Role::Button);
                second_node.set_label("Submit");
                second_node.add_action(accesskit::Action::Click);

                let clicked_count = self.clicked_count.clone();

                div()
                    .id("a11y-root")
                    .debug_selector(|| "a11y.root".to_string())
                    .track_focus(&self.parent_focus)
                    .size_full()
                    .child(
                        div()
                            .id("a11y-error")
                            .debug_selector(|| "a11y.error".to_string())
                            .accessibility(error_node)
                            .w(px(120.))
                            .h(px(20.)),
                    )
                    .child(
                        div()
                            .id("a11y-first")
                            .debug_selector(|| "a11y.first".to_string())
                            .track_focus(&self.first_focus)
                            .tab_index(2)
                            .tab_stop(true)
                            .accessibility(first_node)
                            .on_accessibility_action(move |request, _window, _cx| {
                                if request.action == accesskit::Action::Click {
                                    clicked_count.set(clicked_count.get() + 1);
                                }
                            })
                            .w(px(160.))
                            .h(px(28.)),
                    )
                    .child(
                        div()
                            .id("a11y-second")
                            .debug_selector(|| "a11y.second".to_string())
                            .track_focus(&self.second_focus)
                            .tab_index(1)
                            .tab_stop(true)
                            .accessibility(second_node)
                            .w(px(120.))
                            .h(px(28.)),
                    )
            }
        }

        let clicked_count = Rc::new(Cell::new(0));
        let clicked_count_for_view = clicked_count.clone();
        let (view, cx) = cx.add_window_view(|window, cx| {
            let parent_focus = cx.focus_handle();
            let first_focus = cx.focus_handle().tab_index(2).tab_stop(true);
            let second_focus = cx.focus_handle().tab_index(1).tab_stop(true);
            window.focus(&first_focus);
            RichA11yView {
                parent_focus,
                first_focus,
                second_focus,
                error_node_id: None,
                clicked_count: clicked_count_for_view,
            }
        });

        let error_node_id = cx.update(|window, cx| {
            window.testing_draw_now(cx);
            let initial_snapshot = window.testing_frame_snapshot();
            initial_snapshot
                .nodes
                .iter()
                .find(|node| node.stable_id == "a11y.error")
                .and_then(|node| node.accesskit_node_id)
                .expect("a11y.error must have an AccessKit node id")
        });

        view.update(cx, |this, cx| {
            this.error_node_id = Some(error_node_id);
            cx.notify();
        });

        cx.update(|window, cx| {
            window.testing_draw_now(cx);
            let snapshot = window.testing_frame_snapshot();

            assert_eq!(snapshot.focused_node_id.as_deref(), Some("a11y.first"));
            assert_eq!(
                snapshot.focus_path,
                vec!["a11y.root".to_string(), "a11y.first".to_string()]
            );
            assert_eq!(
                snapshot.tab_order,
                vec!["a11y.second".to_string(), "a11y.first".to_string()]
            );

            let first = snapshot
                .nodes
                .iter()
                .find(|node| node.stable_id == "a11y.first")
                .expect("a11y.first must exist");
            assert_eq!(first.value.as_deref(), Some("Draft"));
            assert_eq!(first.numeric_value, Some(42.5));
            assert_eq!(first.toggled, Some(accesskit::Toggled::True));
            assert_eq!(first.expanded, Some(true));
            assert_eq!(first.selected, Some(false));
            assert_eq!(first.level, Some(2));
            assert_eq!(first.placeholder.as_deref(), Some("Enter title"));
            assert_eq!(first.error_message.as_deref(), Some("Invalid value"));
            assert!(first.actions.contains(&accesskit::Action::Click));
            assert!(first.actions.contains(&accesskit::Action::SetValue));
            assert!(first.actions.contains(&accesskit::Action::Focus));

            let first_node_id = first
                .accesskit_node_id
                .expect("a11y.first must expose accesskit_node_id");
            let second_node_id = snapshot
                .nodes
                .iter()
                .find(|node| node.stable_id == "a11y.second")
                .and_then(|node| node.accesskit_node_id)
                .expect("a11y.second must expose accesskit_node_id");

            // Dispatch Click action through the real GPUI accessibility pipeline.
            assert!(window.testing_dispatch_accessibility_action(
                accesskit::ActionRequest {
                    action: accesskit::Action::Click,
                    target_tree: accesskit::TreeId::ROOT,
                    target_node: first_node_id,
                    data: None,
                },
                cx,
            ));
            assert_eq!(clicked_count.get(), 1);

            // Dispatch Focus action to move focus to a11y.second.
            assert!(window.testing_dispatch_accessibility_action(
                accesskit::ActionRequest {
                    action: accesskit::Action::Focus,
                    target_tree: accesskit::TreeId::ROOT,
                    target_node: second_node_id,
                    data: None,
                },
                cx,
            ));
            window.testing_draw_now(cx);
            let after_focus = window.testing_frame_snapshot();
            assert_eq!(after_focus.focused_node_id.as_deref(), Some("a11y.second"));

            // Unsupported action must return false.
            assert!(!window.testing_dispatch_accessibility_action(
                accesskit::ActionRequest {
                    action: accesskit::Action::Increment,
                    target_tree: accesskit::TreeId::ROOT,
                    target_node: second_node_id,
                    data: None,
                },
                cx,
            ));
        });
    }

    #[cfg(feature = "testing-hooks")]
    #[gpui::test]
    fn testing_settle_diagnostics_and_animation_clock_with_reduced_motion(cx: &mut TestAppContext) {
        use crate::{Animation, AnimationExt as _};

        struct AnimatedView {
            repeating: bool,
            observed_delta: Rc<Cell<f32>>,
        }

        impl Render for AnimatedView {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                let observed_delta = self.observed_delta.clone();
                let animation = if self.repeating {
                    Animation::new(Duration::from_millis(300)).repeat()
                } else {
                    Animation::new(Duration::from_millis(300))
                };
                div().size_full().child(
                    div()
                        .id("animated-box")
                        .w(px(40.))
                        .h(px(40.))
                        .with_animation("fade-box", animation, move |element, delta| {
                            observed_delta.set(delta);
                            element.opacity(delta)
                        }),
                )
            }
        }

        let observed_delta = Rc::new(Cell::new(-1.0_f32));
        let observed_delta_for_view = observed_delta.clone();
        let (view, cx) = cx.add_window_view(|_, _| AnimatedView {
            repeating: false,
            observed_delta: observed_delta_for_view,
        });

        cx.update(|window, cx| {
            // Switch to deterministic virtual clock at t = 0.
            window.testing_advance_animation_clock(Duration::ZERO);
            window.testing_draw_now(cx);
            assert!((observed_delta.get() - 0.0).abs() < 1e-4);

            let diagnostics = window.testing_settle_diagnostics();
            assert!(diagnostics.is_dirty);
            assert_eq!(diagnostics.active_animation_count, 1);
            assert!(!diagnostics.has_repeating_animation);
            assert!(diagnostics.next_frame_callback_count >= 1);

            // Advance halfway (150ms of 300ms).
            window.testing_advance_animation_clock(Duration::from_millis(150));
            window.testing_draw_now(cx);
            assert!(
                (observed_delta.get() - 0.5).abs() < 1e-3,
                "expected midpoint delta 0.5, got {}",
                observed_delta.get()
            );
            assert!(window.testing_is_dirty());

            // Advance to completion (300ms total).
            window.testing_advance_animation_clock(Duration::from_millis(150));
            window.testing_draw_now(cx);
            assert!(
                (observed_delta.get() - 1.0).abs() < 1e-4,
                "expected final delta 1.0, got {}",
                observed_delta.get()
            );
            let settled = window.testing_settle_diagnostics();
            assert!(!settled.is_dirty);
            assert_eq!(settled.active_animation_count, 0);
            assert_eq!(settled.next_frame_callback_count, 0);
        });

        // Repeating animation reports `has_repeating_animation == true` until reduced_motion is enabled.
        view.update(cx, |this, cx| {
            this.repeating = true;
            cx.notify();
        });
        cx.update(|window, cx| {
            window.testing_draw_now(cx);
            let repeating_diag = window.testing_settle_diagnostics();
            assert!(repeating_diag.is_dirty);
            assert!(repeating_diag.has_repeating_animation);
            assert_eq!(repeating_diag.active_animation_count, 1);

            window.testing_set_reduced_motion(true);
            window.testing_draw_now(cx);
            assert!((observed_delta.get() - 1.0).abs() < 1e-4);
            let reduced_diag = window.testing_settle_diagnostics();
            assert!(!reduced_diag.is_dirty);
            assert_eq!(reduced_diag.active_animation_count, 0);
        });
    }

    #[cfg(feature = "testing-hooks")]
    #[gpui::test]
    fn testing_viewport_appearance_and_rotate_dispatch_work_synchronously(cx: &mut TestAppContext) {
        struct InteractiveSurfaceView {
            observed_rotations: Rc<RefCell<Vec<(f32, crate::TouchPhase)>>>,
            _subscriptions: Vec<Subscription>,
        }

        impl Render for InteractiveSurfaceView {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                let observed_rotations = self.observed_rotations.clone();
                div()
                    .id("rotate-target")
                    .debug_selector(|| "rotate.target".to_string())
                    .size_full()
                    .on_rotate(move |event, _window, _cx| {
                        observed_rotations
                            .borrow_mut()
                            .push((event.rotation, event.touch_phase));
                    })
            }
        }

        let observed_rotations = Rc::new(RefCell::new(Vec::new()));
        let observed_rotations_for_view = observed_rotations.clone();
        let bounds_notifications = Rc::new(Cell::new(0_usize));
        let bounds_notifications_clone = bounds_notifications.clone();
        let appearance_notifications = Rc::new(Cell::new(0_usize));
        let appearance_notifications_clone = appearance_notifications.clone();

        let (_view, cx) = cx.add_window_view(|window, cx| {
            let bounds_sub = cx.observe_window_bounds(window, move |_, _window, _cx| {
                bounds_notifications_clone.set(bounds_notifications_clone.get() + 1);
            });
            let appearance_sub = window.observe_window_appearance(move |_window, _cx| {
                appearance_notifications_clone.set(appearance_notifications_clone.get() + 1);
            });
            InteractiveSurfaceView {
                observed_rotations: observed_rotations_for_view,
                _subscriptions: vec![bounds_sub, appearance_sub],
            }
        });

        cx.update(|window, cx| {
            let bounds_before = bounds_notifications.get();
            window.testing_set_viewport_size(size(px(640.), px(480.)), cx);
            assert_eq!(window.viewport_size(), size(px(640.), px(480.)));
            assert_eq!(bounds_notifications.get(), bounds_before + 1);

            let appearance_before = appearance_notifications.get();
            window.testing_set_appearance_override(Some(WindowAppearance::Dark), cx);
            assert_eq!(window.appearance(), WindowAppearance::Dark);
            assert_eq!(appearance_notifications.get(), appearance_before + 1);

            window.testing_set_appearance_override(None, cx);
            assert_eq!(window.appearance(), WindowAppearance::Light);
            assert_eq!(appearance_notifications.get(), appearance_before + 2);

            window.testing_draw_now(cx);
            window.testing_dispatch_input(
                PlatformInput::Rotate(crate::RotateEvent {
                    position: point(px(100.), px(100.)),
                    rotation: 15.5,
                    modifiers: Modifiers::none(),
                    touch_phase: crate::TouchPhase::Moved,
                }),
                cx,
            );
            let recorded = observed_rotations.borrow();
            assert_eq!(recorded.len(), 1);
            assert!((recorded[0].0 - 15.5).abs() < f32::EPSILON);
            assert!(matches!(recorded[0].1, crate::TouchPhase::Moved));
        });
    }

    #[gpui::test]
    fn test_support_l1_utf8_input_overrides_accessibility_and_debug_bounds(
        cx: &mut TestAppContext,
    ) {
        use crate::{
            ElementInputHandler, EntityInputHandler, ExternalPaths, ScrollDelta, TouchPhase,
            UTF16Selection,
        };

        struct L1ContractView {
            focus_handle: FocusHandle,
            text: String,
            scroll_events: usize,
            magnify_events: usize,
            rotate_events: usize,
            dropped_paths: Vec<std::path::PathBuf>,
            appearance_changes: usize,
            resize_changes: usize,
            _subscriptions: Vec<Subscription>,
        }

        impl EntityInputHandler for L1ContractView {
            fn text_for_range(
                &mut self,
                _range: Range<usize>,
                _adjusted_range: &mut Option<Range<usize>>,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> Option<String> {
                Some(self.text.clone())
            }

            fn selected_text_range(
                &mut self,
                _ignore_disabled_input: bool,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> Option<UTF16Selection> {
                let len = self.text.encode_utf16().count();
                Some(UTF16Selection {
                    range: len..len,
                    reversed: false,
                })
            }

            fn marked_text_range(
                &self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> Option<Range<usize>> {
                None
            }

            fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}

            fn replace_text_in_range(
                &mut self,
                _range: Option<Range<usize>>,
                text: &str,
                _window: &mut Window,
                cx: &mut Context<Self>,
            ) {
                self.text.push_str(text);
                cx.notify();
            }

            fn replace_and_mark_text_in_range(
                &mut self,
                _range: Option<Range<usize>>,
                new_text: &str,
                _new_selected_range: Option<Range<usize>>,
                _window: &mut Window,
                cx: &mut Context<Self>,
            ) {
                self.text.push_str(new_text);
                cx.notify();
            }

            fn bounds_for_range(
                &mut self,
                _range_utf16: Range<usize>,
                element_bounds: Bounds<Pixels>,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> Option<Bounds<Pixels>> {
                Some(element_bounds)
            }

            fn character_index_for_point(
                &mut self,
                _point: Point<Pixels>,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> Option<usize> {
                Some(0)
            }
        }

        impl Render for L1ContractView {
            fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let mut label_node = accesskit::Node::new(accesskit::Role::TextInput);
                label_node.set_label("Cyrillic input");
                label_node.set_value(self.text.as_str());

                let entity = cx.entity();
                let focus_handle = self.focus_handle.clone();

                div()
                    .id("l1-root")
                    .debug_selector(|| "l1.root".to_string())
                    .track_focus(&self.focus_handle)
                    .accessibility(label_node)
                    .size_full()
                    .child(
                        crate::canvas(
                            |_, _, _| {},
                            move |bounds, _, window, cx| {
                                window.handle_input(
                                    &focus_handle,
                                    ElementInputHandler::new(bounds, entity),
                                    cx,
                                );
                            },
                        )
                        .size_full(),
                    )
                    .on_scroll_wheel(cx.listener(|this, _event, _window, _cx| {
                        this.scroll_events += 1;
                    }))
                    .on_magnify(cx.listener(|this, _event, _window, _cx| {
                        this.magnify_events += 1;
                    }))
                    .on_rotate(cx.listener(|this, _event, _window, _cx| {
                        this.rotate_events += 1;
                    }))
                    .on_drop::<ExternalPaths>(cx.listener(
                        |this, paths: &ExternalPaths, _window, _cx| {
                            this.dropped_paths = paths.paths().to_vec();
                        },
                    ))
            }
        }

        let (view, cx) = cx.add_window_view(|window, cx| {
            let focus_handle = cx.focus_handle();
            window.focus(&focus_handle);
            let appearance_sub =
                cx.observe_window_appearance(window, |this: &mut L1ContractView, _window, _cx| {
                    this.appearance_changes += 1;
                });
            let bounds_sub =
                cx.observe_window_bounds(window, |this: &mut L1ContractView, _window, _cx| {
                    this.resize_changes += 1;
                });
            L1ContractView {
                focus_handle,
                text: String::new(),
                scroll_events: 0,
                magnify_events: 0,
                rotate_events: 0,
                dropped_paths: Vec::new(),
                appearance_changes: 0,
                resize_changes: 0,
                _subscriptions: vec![appearance_sub, bounds_sub],
            }
        });

        // Owned runtime String works directly with `debug_bounds(&str)` (no Box::leak!).
        let dynamic_selector = format!("{}.{}", "l1", "root");
        let root_bounds = cx
            .debug_bounds(&dynamic_selector)
            .expect("debug_bounds must find dynamic &str selector");
        assert!(!root_bounds.is_empty());

        // UTF-8, Cyrillic, hyphen, space, and punctuation in `simulate_input`.
        cx.simulate_input("Привет, мир! - 42");
        assert_eq!(
            view.read_with(cx, |this, _| this.text.clone()),
            "Привет, мир! - 42"
        );

        // `TestWindow` records the latest AccessKit TreeUpdate.
        let tree = cx
            .testing_accessibility_tree()
            .expect("TestWindow must retain latest accesskit::TreeUpdate");
        assert!(
            tree.nodes
                .iter()
                .any(|(_, node)| node.label() == Some("Cyrillic input")),
            "accessibility tree must contain Cyrillic input node"
        );

        // `testing_set_scale_factor_override` and `testing_set_appearance_override` fire callbacks
        // and keep per-window appearance isolated across multiple windows.
        let second_window = cx.add_window(|_, _| crate::Empty);
        cx.testing_set_scale_factor_override(Some(1.0));
        assert!((cx.update(|window, _| window.scale_factor()) - 1.0).abs() < f32::EPSILON);

        cx.testing_set_appearance_override(Some(WindowAppearance::Dark));
        assert_eq!(
            cx.update(|window, _| window.appearance()),
            WindowAppearance::Dark
        );
        assert_eq!(
            second_window
                .update(cx, |_, window, _| window.appearance())
                .expect("second window must remain open"),
            WindowAppearance::Light,
            "per-window appearance override must not leak into other windows"
        );
        assert!(view.read_with(cx, |this, _| this.appearance_changes) >= 1);

        // `Window::resize` triggers `resize_callback` on `TestWindow`.
        let resize_before = view.read_with(cx, |this, _| this.resize_changes);
        cx.update(|window, _| window.resize(size(px(500.), px(350.))));
        cx.run_until_parked();
        assert_eq!(
            cx.update(|window, _| window.viewport_size()),
            size(px(500.), px(350.))
        );
        assert!(view.read_with(cx, |this, _| this.resize_changes) > resize_before);

        // `TestWindow` tracks `is_active`, `mouse_position`, and `modifiers`.
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        assert!(cx.update(|window, _| window.platform_window.is_active()));

        let center = point(px(50.), px(50.));
        cx.simulate_scroll(
            center,
            ScrollDelta::Pixels(point(px(0.), px(-12.))),
            TouchPhase::Moved,
            Modifiers::shift(),
        );
        assert_eq!(
            cx.update(|window, _| window.platform_window.mouse_position()),
            center
        );
        assert_eq!(
            cx.update(|window, _| window.platform_window.modifiers()),
            Modifiers::shift()
        );
        assert_eq!(view.read_with(cx, |this, _| this.scroll_events), 1);

        cx.simulate_magnify(center, 0.25, TouchPhase::Moved, Modifiers::none());
        assert_eq!(view.read_with(cx, |this, _| this.magnify_events), 1);

        cx.simulate_rotate(center, -10.0, TouchPhase::Moved, Modifiers::none());
        assert_eq!(view.read_with(cx, |this, _| this.rotate_events), 1);

        let dropped = vec![std::path::PathBuf::from("/tmp/example-drop.txt")];
        cx.simulate_file_drop(center, dropped.clone());
        assert_eq!(
            view.read_with(cx, |this, _| this.dropped_paths.clone()),
            dropped
        );
    }

    #[test]
    fn test_app_context_with_platform_text_system_loads_real_metrics_on_macos() {
        let cx = TestAppContext::with_platform_text_system();
        let text_system = cx.text_system();
        #[cfg(all(target_os = "macos", feature = "font-kit"))]
        {
            let families = text_system.all_font_names();
            assert!(
                !families.is_empty(),
                "platform text system on macOS must enumerate real system fonts"
            );
            let font_id = text_system.resolve_font(&crate::font(".SystemUIFont"));
            let advance = text_system
                .advance(font_id, px(14.0), 'W')
                .expect("must compute glyph advance");
            assert!(
                advance.width > px(5.0),
                "real font metrics should produce positive glyph width, got {:?}",
                advance
            );
        }
        #[cfg(not(all(target_os = "macos", feature = "font-kit")))]
        {
            let _ = text_system;
        }
        cx.quit();
    }

    #[crate::test]
    fn test_a11y_click_fallback_blur_and_window_title(cx: &mut TestAppContext) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct View {
            focus: FocusHandle,
            clicks: Arc<AtomicUsize>,
        }

        impl Render for View {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                let clicks = self.clicks.clone();
                let mut button = accesskit::Node::new(accesskit::Role::Button);
                button.set_label("Run");
                div().size_full().child(
                    div()
                        .id("run-btn")
                        .w(px(80.))
                        .h(px(40.))
                        .track_focus(&self.focus)
                        .accessibility(button)
                        .on_mouse_down(MouseButton::Left, move |_, _, _| {
                            clicks.fetch_add(1, Ordering::SeqCst);
                        }),
                )
            }
        }

        let clicks = Arc::new(AtomicUsize::new(0));
        let (window, cx) = cx.add_window_view(|_, cx| View {
            focus: cx.focus_handle(),
            clicks: clicks.clone(),
        });

        assert!(cx.is_window_visible());
        cx.update(|window, cx| {
            assert!(window.is_resizable());
            assert!(window.is_minimizable());
            window.set_window_title("Inspector");
            window.set_visible(false);
            window.refresh();
            let _ = cx;
        });
        assert!(!cx.is_window_visible());
        cx.run_until_parked();

        let button_id = cx.update(|window, _| {
            let tree = window
                .accessibility
                .last_tree_update()
                .expect("accessibility tree should be built in tests");
            assert_eq!(tree.nodes[0].1.label(), Some("Inspector"));
            tree.nodes
                .iter()
                .find(|(_, node)| node.label() == Some("Run"))
                .expect("button node should exist")
                .0
        });

        cx.update(|window, cx| {
            window.perform_a11y_action(button_id, accesskit::Action::Focus, None, cx);
            assert!(window.focused(cx).is_some());

            window.perform_a11y_action(button_id, accesskit::Action::Click, None, cx);
            assert_eq!(clicks.load(Ordering::SeqCst), 1);

            window.perform_a11y_action(button_id, accesskit::Action::Blur, None, cx);
            assert!(window.focused(cx).is_none());
        });
        let _ = window;
    }

    #[gpui::test]
    fn test_disabled_aux_click_prepaint_pointer_capture_and_deferred_api(cx: &mut TestAppContext) {
        use crate::{
            Background, BackgroundKind, ClickEvent, ContentMask, EventEmitter, MouseClickEvent,
            MouseUpEvent, Rgba, StatefulInteractiveElement, deferred, rgba,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        actions!(batch7b_tests, [Batch7bAction]);

        struct CounterEvent(usize);
        struct Emitter;
        impl EventEmitter<CounterEvent> for Emitter {}

        struct View {
            focus: FocusHandle,
            enabled_clicks: Arc<AtomicUsize>,
            aux_clicks: Arc<AtomicUsize>,
            disabled_clicks: Arc<AtomicUsize>,
            prepaint_width: Arc<AtomicUsize>,
            captured_hitbox: Arc<std::sync::Mutex<Option<HitboxId>>>,
        }

        impl Render for View {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                let enabled_clicks = self.enabled_clicks.clone();
                let aux_clicks = self.aux_clicks.clone();
                let disabled_clicks = self.disabled_clicks.clone();
                let prepaint_width = self.prepaint_width.clone();
                let captured_hitbox = self.captured_hitbox.clone();

                let mut disabled_node = accesskit::Node::new(accesskit::Role::Button);
                disabled_node.set_label("Disabled");

                div()
                    .track_focus(&self.focus)
                    .on_action(|_: &Batch7bAction, _, _| {})
                    .child(
                        div()
                            .id("enabled-btn")
                            .w(px(60.))
                            .h(px(30.))
                            .on_prepaint(move |prepaint, _, _| {
                                prepaint_width
                                    .store(prepaint.bounds.size.width.0 as usize, Ordering::SeqCst);
                            })
                            .on_click(move |_, _, _| {
                                enabled_clicks.fetch_add(1, Ordering::SeqCst);
                            })
                            .on_aux_click(move |event, _, _| {
                                if let ClickEvent::Mouse(MouseClickEvent { down, .. }) = event
                                    && down.button == MouseButton::Middle
                                {
                                    aux_clicks.fetch_add(1, Ordering::SeqCst);
                                }
                            })
                            .on_mouse_down_all(move |event, phase, hitbox, window, _| {
                                if phase == DispatchPhase::Capture
                                    && event.button == MouseButton::Right
                                    && hitbox.is_hovered(window)
                                {
                                    window.capture_pointer(hitbox.id);
                                    *captured_hitbox.lock().unwrap() = window.captured_hitbox();
                                }
                            }),
                    )
                    .child(
                        div()
                            .id("disabled-btn")
                            .w(px(60.))
                            .h(px(30.))
                            .disabled(true)
                            .disabled_style(|s| s.opacity(0.5))
                            .accessibility(disabled_node)
                            .on_click(move |_, _, _| {
                                disabled_clicks.fetch_add(1, Ordering::SeqCst);
                            }),
                    )
                    .child(
                        deferred(div().w(px(10.)).h(px(10.)))
                            .priority_auto()
                            .content_mask(ContentMask {
                                bounds: Bounds::new(point(px(0.), px(0.)), size(px(50.), px(50.))),
                            }),
                    )
            }
        }

        // Verify Rgba::alpha/opacity, Background::kind, App::reduce_motion, and App::emit.
        let color: Rgba = rgba(0x336699ff);
        assert!((color.alpha(0.5).a - 0.5).abs() < 1e-5);
        assert!((color.alpha(0.5).opacity(0.5).a - 0.25).abs() < 1e-5);
        assert!(matches!(
            Background::from(crate::red()).kind(),
            BackgroundKind::Solid(_)
        ));

        let received_events = Arc::new(AtomicUsize::new(0));
        let _emitter = cx.update(|cx| {
            assert!(!cx.reduce_motion());
            cx.set_reduce_motion(true);
            assert!(cx.reduce_motion());
            cx.set_reduce_motion(false);

            let emitter = cx.new(|_| Emitter);
            let received = received_events.clone();
            cx.subscribe(&emitter, move |_, event: &CounterEvent, _| {
                received.fetch_add(event.0, Ordering::SeqCst);
            })
            .detach();
            cx.emit(&emitter, CounterEvent(7));
            emitter
        });
        cx.run_until_parked();
        assert_eq!(received_events.load(Ordering::SeqCst), 7);

        let enabled_clicks = Arc::new(AtomicUsize::new(0));
        let aux_clicks = Arc::new(AtomicUsize::new(0));
        let disabled_clicks = Arc::new(AtomicUsize::new(0));
        let prepaint_width = Arc::new(AtomicUsize::new(0));
        let captured_hitbox = Arc::new(std::sync::Mutex::new(None));

        let (view, cx) = cx.add_window_view(|_, cx| View {
            focus: cx.focus_handle(),
            enabled_clicks: enabled_clicks.clone(),
            aux_clicks: aux_clicks.clone(),
            disabled_clicks: disabled_clicks.clone(),
            prepaint_width: prepaint_width.clone(),
            captured_hitbox: captured_hitbox.clone(),
        });
        cx.run_until_parked();

        assert_eq!(prepaint_width.load(Ordering::SeqCst), 60);

        // Verify is_action_available_in and AccessKit disabled flag.
        let focus = view.read_with(cx, |view, _| view.focus.clone());
        cx.update(|window, _| {
            assert!(window.is_action_available_in(&Batch7bAction, &focus));
            let tree = window
                .accessibility
                .last_tree_update()
                .expect("accessibility tree should be built");
            let disabled_node = &tree
                .nodes
                .iter()
                .find(|(_, node)| node.label() == Some("Disabled"))
                .expect("disabled node should exist")
                .1;
            assert!(disabled_node.is_disabled());
        });

        // Middle click fires on_aux_click, not on_click.
        cx.simulate_click(point(px(20.), px(15.)), Modifiers::none());
        assert_eq!(enabled_clicks.load(Ordering::SeqCst), 1);
        assert_eq!(aux_clicks.load(Ordering::SeqCst), 0);

        cx.simulate_mouse_down(
            point(px(20.), px(15.)),
            MouseButton::Middle,
            Modifiers::none(),
        );
        cx.simulate_mouse_up(
            point(px(20.), px(15.)),
            MouseButton::Middle,
            Modifiers::none(),
        );
        assert_eq!(enabled_clicks.load(Ordering::SeqCst), 1);
        assert_eq!(aux_clicks.load(Ordering::SeqCst), 1);

        // Disabled button ignores clicks.
        cx.simulate_click(point(px(20.), px(45.)), Modifiers::none());
        assert_eq!(disabled_clicks.load(Ordering::SeqCst), 0);

        // Right mouse down captures pointer and MouseUp releases it automatically.
        cx.simulate_mouse_down(
            point(px(20.), px(15.)),
            MouseButton::Right,
            Modifiers::none(),
        );
        let captured = *captured_hitbox.lock().unwrap();
        assert!(captured.is_some());
        cx.update(|window, _| {
            assert_eq!(window.captured_hitbox(), captured);
            assert!(captured.unwrap().is_hovered(window));
        });
        cx.simulate_event(MouseUpEvent {
            button: MouseButton::Right,
            position: point(px(200.), px(200.)),
            modifiers: Modifiers::none(),
            click_count: 1,
        });
        cx.update(|window, _| {
            assert_eq!(window.captured_hitbox(), None);
        });
    }

    #[gpui::test]
    fn cached_view_reuses_debug_bounds_and_testing_maps(cx: &mut TestAppContext) {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        struct Inner {
            renders: Arc<AtomicUsize>,
            focus_handle: FocusHandle,
        }

        impl Render for Inner {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                self.renders.fetch_add(1, Ordering::SeqCst);
                div()
                    .id("cached-inner-hit")
                    .w(px(120.))
                    .h(px(40.))
                    .track_focus(&self.focus_handle)
                    .debug_selector(|| "cached.inner.target".to_string())
                    .on_mouse_down(MouseButton::Left, |_, _, _| {})
            }
        }

        struct Outer {
            inner: Entity<Inner>,
            tick: usize,
        }

        impl Render for Outer {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div()
                    .debug_selector(|| "cached.outer.root".to_string())
                    .child(format!("tick-{}", self.tick))
                    .child(
                        AnyView::from(self.inner.clone()).cached(crate::StyleRefinement::default()),
                    )
            }
        }

        let renders = Arc::new(AtomicUsize::new(0));
        let renders_for_view = renders.clone();
        let (outer, cx) = cx.add_window_view(|_, cx| {
            let inner = cx.new(|cx| Inner {
                renders: renders_for_view,
                focus_handle: cx.focus_handle(),
            });
            Outer { inner, tick: 0 }
        });

        let expected = cx
            .debug_bounds("cached.inner.target")
            .expect("first frame must record cached inner debug_bounds");
        assert!(!expected.is_empty());
        assert_eq!(renders.load(Ordering::SeqCst), 1);

        for tick in 1..=3 {
            outer.update(cx, |view, cx| {
                view.tick = tick;
                cx.notify();
            });
            let _ = cx.update(|window, cx| window.draw(cx));
            assert_eq!(
                renders.load(Ordering::SeqCst),
                1,
                "clean inner view must reuse cached paint on tick {tick}"
            );
            assert_eq!(cx.debug_bounds("cached.inner.target"), Some(expected));
            assert!(cx.debug_bounds("cached.outer.root").is_some());
            #[cfg(feature = "testing-hooks")]
            cx.update(|window, _| {
                assert!(
                    window
                        .rendered_frame
                        .testing_debug_bounds
                        .contains_key("cached.inner.target")
                );
                let hitbox_id = window
                    .rendered_frame
                    .testing_node_hitboxes
                    .get("cached.inner.target")
                    .copied()
                    .expect("cached node hitbox must be replayed");
                assert_eq!(
                    window
                        .rendered_frame
                        .testing_hitbox_ids
                        .get(&hitbox_id)
                        .map(String::as_str),
                    Some("cached.inner.target")
                );
                assert!(
                    window
                        .rendered_frame
                        .testing_focus_ids
                        .values()
                        .any(|id| id == "cached.inner.target")
                );
            });
        }
    }

    #[gpui::test]
    fn empty_dispatch_tree_before_first_draw_handles_queries_and_actions(cx: &mut TestAppContext) {
        crate::actions!(empty_dispatch_tree_test, [TestOpenWindowAction]);

        struct ActionView {
            focus_handle: FocusHandle,
            handled: Rc<Cell<bool>>,
        }

        impl Render for ActionView {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                let handled = self.handled.clone();
                div()
                    .track_focus(&self.focus_handle)
                    .on_action(move |_: &TestOpenWindowAction, _window, _cx| {
                        handled.set(true);
                    })
                    .size_full()
            }
        }

        let handled = Rc::new(Cell::new(false));
        let (view, cx) = cx.add_window_view(|window, cx| {
            let focus_handle = cx.focus_handle();
            window.focus(&focus_handle);
            ActionView {
                focus_handle,
                handled: handled.clone(),
            }
        });

        // На TestPlatform `open_window` по-прежнему выполняет первичный `draw` синхронно.
        cx.update(|window, _| {
            assert!(!window.rendered_frame.dispatch_tree.is_empty());
        });

        // Имитируем состояние окна на macOS между возвратом из `open_window` и первым `displayLayer:`.
        let focus_handle = view.read_with(cx, |view, _| view.focus_handle.clone());
        cx.update(|window, cx| {
            window.rendered_frame.dispatch_tree.clear();
            assert!(window.rendered_frame.dispatch_tree.is_empty());
            assert!(window.context_stack().is_empty());
            assert!(window.available_actions(cx).is_empty());
            assert!(!window.is_action_available(&TestOpenWindowAction, cx));
            assert!(!window.is_action_available_in(&TestOpenWindowAction, &focus_handle));

            window.dispatch_action(Box::new(TestOpenWindowAction), cx);
        });
        cx.run_until_parked();

        assert!(handled.get());
        cx.update(|window, cx| {
            assert!(!window.rendered_frame.dispatch_tree.is_empty());
            assert!(window.is_action_available(&TestOpenWindowAction, cx));
        });
    }
}
