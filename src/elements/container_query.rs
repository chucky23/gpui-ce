use refineable::Refineable as _;

use crate::{
    AnyElement, App, Bounds, Element, ElementId, GlobalElementId, InspectorElementId, IntoElement,
    LayoutId, Pixels, Style, StyleRefinement, Styled, Window,
};

/// Constructs a [`ContainerQuery`] element whose child tree is built lazily during prepaint
/// once the container's laid-out [`Bounds<Pixels>`] are known.
///
/// The container's own dimensions must be constrained externally via style (analogous to CSS
/// `container-type: size`), because its children are laid out after the container's bounds are
/// resolved.
pub fn container_query<E: IntoElement>(
    id: impl Into<ElementId>,
    render: impl 'static + FnOnce(Bounds<Pixels>, &mut Window, &mut App) -> E,
) -> ContainerQuery {
    ContainerQuery {
        id: id.into(),
        render: Some(Box::new(move |bounds, window, cx| {
            render(bounds, window, cx).into_any_element()
        })),
        style: StyleRefinement::default(),
    }
}

/// An element that resolves its own layout bounds before constructing, laying out, and painting
/// its child subtree — enabling responsive container queries without a 1-frame layout lag.
pub struct ContainerQuery {
    id: ElementId,
    render: Option<Box<dyn FnOnce(Bounds<Pixels>, &mut Window, &mut App) -> AnyElement>>,
    style: StyleRefinement,
}

impl IntoElement for ContainerQuery {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for ContainerQuery {
    type RequestLayoutState = Style;
    type PrepaintState = Option<AnyElement>;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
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
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.refine(&self.style);
        let layout_id = window.request_layout(style.clone(), [], cx);
        (layout_id, style)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        style: &mut Style,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let render = self.render.take()?;
        let mut child = window.with_text_style(style.text_style().cloned(), |window| {
            render(bounds, window, cx)
        });
        window.with_text_style(style.text_style().cloned(), |window| {
            child.layout_as_root(bounds.size.into(), window, cx);
            child.prepaint_at(bounds.origin, window, cx);
        });
        Some(child)
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        style: &mut Style,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(mut child) = prepaint.take() else {
            return;
        };
        style.paint(bounds, window, cx, |window, cx| {
            window.with_text_style(style.text_style().cloned(), |window| {
                child.paint(window, cx);
            });
        });
    }
}

impl Styled for ContainerQuery {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        Context, HitboxBehavior, InteractiveElement, IntoElement, ParentElement, Pixels, Render,
        StatefulInteractiveElement, Styled, TestAppContext, VisualTestContext, Window,
        container_query, div, point, px,
    };
    use std::{cell::Cell, rc::Rc};

    struct ResponsiveView {
        width: Pixels,
        observed_compact: Rc<Cell<bool>>,
    }

    impl Render for ResponsiveView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let observed_compact = self.observed_compact.clone();
            div().w(self.width).h(px(200.)).child(
                container_query("responsive-panel", move |bounds, _window, _cx| {
                    let compact = bounds.size.width < px(400.);
                    observed_compact.set(compact);
                    if compact {
                        div().id("compact-layout").size_full()
                    } else {
                        div().id("wide-layout").size_full()
                    }
                })
                .size_full(),
            )
        }
    }

    #[crate::test]
    fn container_query_renders_for_resolved_bounds_on_first_frame(cx: &mut TestAppContext) {
        let observed_compact = Rc::new(Cell::new(false));
        let observed_clone = observed_compact.clone();
        let window = cx.add_window(move |_, _| ResponsiveView {
            width: px(300.),
            observed_compact: observed_clone,
        });
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        assert!(observed_compact.get());

        window
            .update(&mut cx, |view, _window, cx| {
                view.width = px(600.);
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        assert!(!observed_compact.get());
    }

    struct OcclusionView;

    impl Render for OcclusionView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .relative()
                .size(px(200.))
                .child(div().id("bottom").size(px(200.)).on_click(|_, _, _| {}))
                .child(
                    div()
                        .id("top-overlay")
                        .absolute()
                        .left(px(50.))
                        .top(px(50.))
                        .size(px(100.))
                        .occlude(),
                )
        }
    }

    #[crate::test]
    fn window_hit_test_inspection_reports_occlusion_and_bounds(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| OcclusionView);
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();

        cx.update(|window, _cx| {
            let uncovered = window.hit_test(point(px(10.), px(10.)));
            let covered = window.hit_test(point(px(80.), px(80.)));

            assert!(!uncovered.ids.is_empty());
            assert!(!covered.ids.is_empty());

            let bottom_id = uncovered.top_hitbox().expect("bottom hitbox");
            let overlay_id = covered.top_hitbox().expect("overlay hitbox");
            assert_ne!(bottom_id, overlay_id);
            assert!(covered.is_hovered(overlay_id));
            assert!(!covered.contains(bottom_id));

            let hitboxes = window.hit_test_hitboxes(point(px(80.), px(80.)));
            assert_eq!(hitboxes.len(), 1);
            assert_eq!(hitboxes[0].behavior, HitboxBehavior::BlockMouse);
            assert_eq!(window.hitbox_bounds(overlay_id), Some(hitboxes[0].bounds));
        });
    }
}
