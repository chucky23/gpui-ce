use crate::{
    AnyElement, App, Bounds, ContentMask, Element, Global, GlobalElementId, InspectorElementId,
    IntoElement, LayoutId, Pixels, Window,
};

#[derive(Default)]
pub(crate) struct DeferredPriorityStack(pub(crate) Vec<usize>);

impl Global for DeferredPriorityStack {}

/// Determines the draw priority of a [`Deferred`] element.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeferredPriority {
    /// Automatically assigns a priority one higher than any enclosing deferred element
    /// (or `1` when not nested inside another deferred element).
    Auto,
    /// Uses an explicit numeric priority; higher values draw on top of lower ones.
    Value(usize),
}

impl Default for DeferredPriority {
    fn default() -> Self {
        Self::Value(0)
    }
}

impl From<usize> for DeferredPriority {
    fn from(value: usize) -> Self {
        Self::Value(value)
    }
}

impl DeferredPriority {
    pub(crate) fn evaluate(&self, cx: &App) -> usize {
        match self {
            Self::Auto => cx
                .try_global::<DeferredPriorityStack>()
                .and_then(|stack| stack.0.last().copied())
                .map_or(1, |priority| priority.saturating_add(1)),
            Self::Value(priority) => *priority,
        }
    }
}

/// Builds a `Deferred` element, which delays the layout and paint of its child.
pub fn deferred(child: impl IntoElement) -> Deferred {
    Deferred {
        child: Some(child.into_any_element()),
        priority: DeferredPriority::default(),
        content_mask: None,
    }
}

/// An element which delays the painting of its child until after all of
/// its ancestors, while keeping its layout as part of the current element tree.
pub struct Deferred {
    child: Option<AnyElement>,
    priority: DeferredPriority,
    content_mask: Option<ContentMask<Pixels>>,
}

impl Deferred {
    /// Sets the `priority` value of the `deferred` element, which
    /// determines the drawing order relative to other deferred elements,
    /// with higher values being drawn on top.
    pub fn with_priority(self, priority: usize) -> Self {
        self.priority(priority)
    }

    /// Sets a priority for the element. A higher priority conceptually means painting the element
    /// on top of deferred draws with a lower priority (i.e. closer to the viewer).
    pub fn priority(mut self, priority: impl Into<DeferredPriority>) -> Self {
        self.priority = priority.into();
        self
    }

    /// Automatically chooses a priority higher than any enclosing [`Deferred`] element.
    pub fn priority_auto(mut self) -> Self {
        self.priority = DeferredPriority::Auto;
        self
    }

    /// Applies a [`ContentMask`] when prepainting and painting the deferred subtree.
    pub fn content_mask(mut self, mask: ContentMask<Pixels>) -> Self {
        self.content_mask = Some(mask);
        self
    }
}

impl Element for Deferred {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<crate::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let layout_id = self.child.as_mut().unwrap().request_layout(window, cx);
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let child = self.child.take().unwrap();
        let element_offset = window.element_offset();
        let priority = self.priority.evaluate(cx);
        window.defer_draw_with_mask(child, element_offset, priority, self.content_mask)
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        _window: &mut Window,
        _cx: &mut App,
    ) {
    }
}

impl IntoElement for Deferred {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}
