//! Semantic elements collected in paint order for the platform accessibility tree.

use std::rc::Rc;

use accesskit::{
    Action, ActionRequest, Affine, Node, NodeId, Rect, Role, Tree, TreeId, TreeUpdate,
};
use collections::FxHashMap;

use crate::{App, Bounds, FocusHandle, FocusId, GlobalElementId, Pixels, Window};

pub(crate) type ActionCallback = Rc<dyn Fn(&ActionRequest, &mut Window, &mut App)>;

#[derive(Clone)]
pub(crate) enum SemanticPaint {
    Enter(Rc<SemanticElement>),
    Exit,
}

#[cfg(feature = "testing-hooks")]
#[derive(Clone, Default)]
pub(crate) struct TestingSemanticMeta {
    pub selector: Option<String>,
    pub hitbox_id: Option<crate::HitboxId>,
    pub bounds: Bounds<Pixels>,
    pub raw_bounds: Bounds<Pixels>,
    pub clipped: bool,
}

pub(crate) struct SemanticElement {
    pub scope: GlobalElementId,
    pub anonymous: bool,
    pub node: Node,
    pub focus: Option<FocusHandle>,
    pub action: Option<ActionCallback>,
    #[cfg(feature = "testing-hooks")]
    pub testing: TestingSemanticMeta,
}

fn logical_rect(bounds: Bounds<crate::ScaledPixels>, scale: f32) -> Rect {
    if bounds.is_empty() {
        return Rect::ZERO;
    }
    Rect::new(
        (bounds.left().0 / scale).into(),
        (bounds.top().0 / scale).into(),
        (bounds.right().0 / scale).into(),
        (bounds.bottom().0 / scale).into(),
    )
}

impl Window {
    pub(crate) fn begin_semantic_element(
        &mut self,
        key: Option<&GlobalElementId>,
        mut node: Node,
        bounds: Bounds<Pixels>,
        focus: Option<FocusHandle>,
        action: Option<ActionCallback>,
        #[cfg(feature = "testing-hooks")] testing: TestingSemanticMeta,
    ) {
        let scale = self.scale_factor();
        let visible = self
            .content_mask()
            .visible_bounds(bounds, self.element_transform(), scale);
        node.set_bounds(logical_rect(visible, scale));
        let element = SemanticElement {
            scope: key
                .cloned()
                .unwrap_or_else(|| GlobalElementId(self.element_id_stack.as_slice().into())),
            anonymous: key.is_none(),
            node,
            focus,
            action,
            #[cfg(feature = "testing-hooks")]
            testing,
        };
        self.next_frame
            .semantic_paint
            .push(SemanticPaint::Enter(Rc::new(element)));
    }
}

#[derive(Clone, Hash, PartialEq, Eq)]
enum SemanticId {
    Element(GlobalElementId),
    Position {
        scope: GlobalElementId,
        parent: NodeId,
        role: Role,
        index: usize,
    },
}

#[derive(Default)]
pub(crate) struct AccessibilityTree {
    next_id: u64,
    ids: FxHashMap<SemanticId, NodeId>,
    handlers: FxHashMap<NodeId, Rc<SemanticElement>>,
    previous: Option<TreeUpdate>,
    #[cfg(feature = "testing-hooks")]
    paint_node_ids: FxHashMap<usize, NodeId>,
    #[cfg(feature = "testing-hooks")]
    nodes_by_id: FxHashMap<NodeId, Node>,
}

impl AccessibilityTree {
    pub fn update(
        &mut self,
        elements: &[SemanticPaint],
        focused: Option<FocusId>,
        viewport: Rect,
        scale: f64,
        title: Option<&str>,
    ) -> Option<TreeUpdate> {
        let root = NodeId(0);
        let mut root_node = Node::new(Role::Window);
        if let Some(title) = title {
            root_node.set_label(title);
        }
        root_node.set_bounds(viewport);
        root_node.set_transform(Affine::scale(scale));
        let mut nodes = vec![(root, root_node)];
        let mut parents = vec![(0, false)];
        let mut live_ids = FxHashMap::default();
        let mut positions = FxHashMap::default();
        self.handlers.clear();
        #[cfg(feature = "testing-hooks")]
        {
            self.paint_node_ids.clear();
            self.nodes_by_id.clear();
        }
        let mut focus = root;
        for event in elements {
            match event {
                SemanticPaint::Enter(element) => {
                    // Count the final paint stream, including replayed cached subtrees.
                    let key = if element.anonymous {
                        let parent = nodes[parents.last().map_or(0, |&(index, _)| index)].0;
                        let role = element.node.role();
                        let index = positions.entry((&element.scope, parent, role)).or_insert(0);
                        let key = SemanticId::Position {
                            scope: element.scope.clone(),
                            parent,
                            role,
                            index: *index,
                        };
                        *index += 1;
                        key
                    } else {
                        SemanticId::Element(element.scope.clone())
                    };
                    let id = self.ids.remove(&key).unwrap_or_else(|| {
                        self.next_id += 1;
                        NodeId(self.next_id)
                    });
                    live_ids.insert(key, id);
                    let mut node = element.node.clone();
                    node.clear_children();
                    if let Some(&(parent, ancestor_blocked)) = parents.last() {
                        let blocked = ancestor_blocked || node.is_disabled() || node.is_hidden();
                        if !blocked {
                            if let Some(handle) = &element.focus {
                                node.add_action(Action::Focus);
                                if focused == Some(handle.id) {
                                    focus = id;
                                }
                            }
                            self.handlers.insert(id, element.clone());
                        }
                        nodes[parent].1.push_child(id);
                        parents.push((nodes.len(), blocked));
                        #[cfg(feature = "testing-hooks")]
                        {
                            self.paint_node_ids.insert(Rc::as_ptr(element) as usize, id);
                            self.nodes_by_id.insert(id, node.clone());
                        }
                        nodes.push((id, node));
                    }
                }
                SemanticPaint::Exit => {
                    parents.pop();
                }
            }
        }
        self.ids = live_ids;
        let tree = TreeUpdate {
            nodes,
            tree: Some(Tree::new(root)),
            tree_id: TreeId::ROOT,
            focus,
        };
        if self.previous.as_ref() == Some(&tree) {
            return None;
        }
        self.previous = Some(tree.clone());
        Some(tree)
    }

    pub fn target(&self, request: &ActionRequest) -> Option<Rc<SemanticElement>> {
        if request.target_tree != TreeId::ROOT {
            return None;
        }
        let element = self.handlers.get(&request.target_node)?;
        let supported = element.node.supports_action(request.action)
            || (request.action == Action::Focus && element.focus.is_some())
            || request.action == Action::Blur
            || (request.action == Action::Click
                && element.node.bounds().is_some_and(|rect| !rect.is_empty()));
        supported.then(|| element.clone())
    }

    #[cfg(feature = "testing-hooks")]
    pub fn node_id_for_element(&self, element: &Rc<SemanticElement>) -> Option<NodeId> {
        self.paint_node_ids
            .get(&(Rc::as_ptr(element) as usize))
            .copied()
    }

    #[cfg(feature = "testing-hooks")]
    pub fn node(&self, node_id: NodeId) -> Option<&Node> {
        self.nodes_by_id.get(&node_id)
    }

    #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
    pub fn last_tree_update(&self) -> Option<&TreeUpdate> {
        self.previous.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ElementId;
    use std::sync::Arc;

    fn enter(key: &'static str, node: Node) -> SemanticPaint {
        SemanticPaint::Enter(Rc::new(SemanticElement {
            scope: GlobalElementId(Arc::from([ElementId::from(key)])),
            anonymous: false,
            focus: None,
            action: None,
            node,
            #[cfg(feature = "testing-hooks")]
            testing: TestingSemanticMeta::default(),
        }))
    }

    fn click(id: NodeId) -> ActionRequest {
        ActionRequest {
            action: Action::Click,
            target_tree: TreeId::ROOT,
            target_node: id,
            data: None,
        }
    }

    #[test]
    fn repeated_anonymous_headings_survive_repaint_and_rename() {
        let heading = |label: &str| {
            let mut node = Node::new(Role::Heading);
            node.set_label(label);
            SemanticPaint::Enter(Rc::new(SemanticElement {
                scope: GlobalElementId::default(),
                anonymous: true,
                focus: None,
                action: None,
                node,
                #[cfg(feature = "testing-hooks")]
                testing: TestingSemanticMeta::default(),
            }))
        };
        let pair = |label: &str| {
            [
                heading("Quiet interfaces"),
                SemanticPaint::Exit,
                heading(label),
                SemanticPaint::Exit,
            ]
        };
        let mut tree = AccessibilityTree::default();
        let original = tree
            .update(&pair("Quiet interfaces"), None, Rect::ZERO, 1., None)
            .unwrap();
        assert_ne!(original.nodes[1].0, original.nodes[2].0);
        assert!(
            tree.update(&pair("Quiet interfaces"), None, Rect::ZERO, 1., None)
                .is_none()
        );
        let changed = tree
            .update(&pair("Renamed"), None, Rect::ZERO, 1., None)
            .unwrap();
        assert_eq!(original.nodes[1].0, changed.nodes[1].0);
        assert_eq!(original.nodes[2].0, changed.nodes[2].0);
    }

    #[test]
    fn retina_transformed_elements_are_clipped_in_screen_space() {
        use crate::{ContentMask, TransformationMatrix, point, px, size};

        let bounds =
            |x, y, width, height| Bounds::new(point(px(x), px(y)), size(px(width), px(height)));
        let mask = ContentMask {
            bounds: bounds(0., 0., 100., 60.),
        };
        let transform = TransformationMatrix {
            rotation_scale: [[2., 0.], [0., 2.]],
            translation: [-160., 10.],
        };
        let rect = |bounds, transform| logical_rect(mask.visible_bounds(bounds, transform, 2.), 2.);
        assert_eq!(
            rect(bounds(80., 10., 40., 20.), transform),
            Rect::new(80., 25., 100., 60.)
        );
        assert_eq!(rect(bounds(0., 10., 30., 20.), transform), Rect::ZERO);

        let moved_into_view = TransformationMatrix {
            translation: [-320., 10.],
            ..transform
        };
        assert_eq!(
            rect(bounds(115., 10., 10., 10.), moved_into_view),
            Rect::new(70., 25., 90., 45.)
        );
    }

    #[test]
    fn replay_preserves_identity_and_removal_discards_stale_actions() {
        let mut tree = AccessibilityTree::default();
        let mut button = Node::new(Role::Button);
        button.add_action(Action::Click);
        let group = enter("group", Node::new(Role::Group));
        let original = [
            group.clone(),
            enter("one", button.clone()),
            SemanticPaint::Exit,
            SemanticPaint::Exit,
        ];
        let initial = tree
            .update(&original, None, Rect::ZERO, 2.0, Some("Main Window"))
            .unwrap();
        let group_id = initial.nodes[1].0;
        let button_id = initial.nodes[2].0;
        assert_eq!(initial.nodes[0].1.label(), Some("Main Window"));
        assert_eq!(initial.nodes[0].1.children(), &[group_id]);
        assert_eq!(initial.nodes[1].1.children(), &[button_id]);
        assert_eq!(initial.nodes[0].1.transform(), Some(&Affine::scale(2.0)));
        assert!(tree.target(&click(button_id)).is_some());
        assert!(
            tree.update(&original, None, Rect::ZERO, 2.0, Some("Main Window"))
                .is_none()
        );

        button.set_disabled();
        let disabled = [
            group,
            enter("one", button),
            SemanticPaint::Exit,
            SemanticPaint::Exit,
        ];
        let updated = tree
            .update(&disabled, None, Rect::ZERO, 2.0, Some("Main Window"))
            .unwrap();
        assert_eq!(updated.nodes[2].0, button_id);
        assert!(tree.target(&click(button_id)).is_none());

        let mut hidden_group = Node::new(Role::Group);
        hidden_group.set_hidden();
        let hidden = [
            enter("group", hidden_group),
            original[1].clone(),
            SemanticPaint::Exit,
            SemanticPaint::Exit,
        ];
        tree.update(&hidden, None, Rect::ZERO, 2.0, Some("Main Window"));
        assert!(tree.target(&click(button_id)).is_none());

        tree.update(&[], None, Rect::ZERO, 2.0, Some("Main Window"));
        let replaced = tree
            .update(&original, None, Rect::ZERO, 2.0, Some("Main Window"))
            .unwrap();
        let new_id = replaced.nodes[2].0;
        assert_ne!(new_id, button_id);
        assert!(tree.target(&click(button_id)).is_none());
        assert!(tree.target(&click(new_id)).is_some());
    }
}
