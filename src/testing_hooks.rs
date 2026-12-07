//! Opt-in hooks for automated UI inspection, non-activating background execution,
//! and offscreen GPU frame readback.

use crate::{Bounds, EntityId, HitboxId, Pixels, Size};

/// macOS application activation policy used when launching an `Application`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MacActivationPolicy {
    /// Standard desktop application policy (`NSApplicationActivationPolicyRegular`).
    #[default]
    Regular,
    /// Non-activating background policy (`NSApplicationActivationPolicyProhibited`):
    /// no Dock icon, no Cmd+Tab entry, and no foreground focus stealing.
    Prohibited,
}

/// Snapshot of a single semantic or selector-annotated node from the last rendered frame.
#[derive(Debug, Clone)]
pub struct TestingSemanticNode {
    /// Stable identifier of the element (`debug_selector` or `GlobalElementId`).
    pub stable_id: String,
    /// Semantic role name (derived from `accesskit::Role` or `"generic"`).
    pub role: String,
    /// Optional human-readable label.
    pub label: Option<String>,
    /// Optional parent node stable identifier.
    pub parent_id: Option<String>,
    /// Visible clipped bounds in logical window pixels.
    pub bounds: Bounds<Pixels>,
    /// Unclipped bounds in logical window pixels.
    pub raw_bounds: Bounds<Pixels>,
    /// Whether the node is visible (non-hidden and non-empty clipped bounds).
    pub visible: bool,
    /// Whether the node is enabled.
    pub enabled: bool,
    /// Whether the node holds window focus.
    pub focused: bool,
    /// Whether the node was clipped relative to its unclipped bounds.
    pub clipped: bool,
    /// Whether real GPUI `hit_test` at the node's center delivers pointer input to this node.
    pub receives_input: bool,
    /// Identifier of the topmost occluding node or hitbox if pointer input is blocked.
    pub covered_by: Option<String>,
    /// Associated hitbox identifier, if the element registered one during paint.
    pub hitbox_id: Option<HitboxId>,
    /// Live AccessKit node identifier in the window accessibility tree, if backed by a semantic node.
    pub accesskit_node_id: Option<accesskit::NodeId>,
    /// Current textual value reported by AccessKit (`Node::value`).
    pub value: Option<String>,
    /// Current numeric value reported by AccessKit (`Node::numeric_value`).
    pub numeric_value: Option<f64>,
    /// Toggle state reported by AccessKit (`Node::toggled`).
    pub toggled: Option<accesskit::Toggled>,
    /// Expanded or collapsed state reported by AccessKit (`Node::is_expanded`).
    pub expanded: Option<bool>,
    /// Selection state reported by AccessKit (`Node::is_selected`).
    pub selected: Option<bool>,
    /// Hierarchical level reported by AccessKit (`Node::level`, for example heading level).
    pub level: Option<usize>,
    /// AccessKit actions supported by this node.
    pub actions: Vec<accesskit::Action>,
    /// Placeholder text reported by AccessKit (`Node::placeholder`).
    pub placeholder: Option<String>,
    /// Resolved error message text referenced by AccessKit (`Node::error_message`).
    pub error_message: Option<String>,
    /// Optional Rust source location when `inspector` or `debug_assertions` is active.
    pub source_location: Option<&'static std::panic::Location<'static>>,
}

/// Snapshot of the semantic tree and hit-test state for a rendered window frame.
#[derive(Debug, Clone)]
pub struct TestingFrameSnapshot {
    /// Monotonic identifier of the rendered frame.
    pub frame_id: u64,
    /// Window viewport size in logical pixels.
    pub viewport: Size<Pixels>,
    /// Effective display scale factor of the window.
    pub scale_factor: f32,
    /// Whether the window was active in the rendered frame.
    pub window_active: bool,
    /// Stable identifier of the currently focused node in the rendered frame, if any.
    pub focused_node_id: Option<String>,
    /// Ordered focus ancestor chain from root scope to the focused leaf.
    pub focus_path: Vec<String>,
    /// Ordered list of active tab-stop node identifiers from `rendered_frame.tab_stops`.
    pub tab_order: Vec<String>,
    /// Flattened list of semantic and selector-annotated nodes in paint order.
    pub nodes: Vec<TestingSemanticNode>,
}

/// Detailed diagnostic breakdown explaining why a window is or is not settled.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TestingSettleDiagnostics {
    /// Whether `Window::testing_is_dirty()` currently reports the window as dirty.
    pub is_dirty: bool,
    /// Whether the window invalidator has pending layout or paint work.
    pub window_invalidated: bool,
    /// Number of views currently marked dirty.
    pub dirty_view_count: usize,
    /// Identifiers of views currently marked dirty, in deterministic order.
    pub dirty_views: Vec<EntityId>,
    /// Number of queued `on_next_frame` callbacks awaiting the next frame draw.
    pub next_frame_callback_count: usize,
    /// Number of `AnimationElement` instances that requested another animation frame.
    pub active_animation_count: usize,
    /// Identifiers of active `AnimationElement` instances from the last rendered frame.
    pub active_animations: Vec<String>,
    /// Whether any active `AnimationElement` is configured to repeat indefinitely (`!oneshot`).
    pub has_repeating_animation: bool,
}

/// Parameters for synchronous offscreen GPU rendering and pixel readback.
#[derive(Debug, Clone, Copy)]
pub struct OffscreenRenderRequest {
    /// Optional deterministic scale factor override for the offscreen render target.
    pub scale_override: Option<f32>,
    /// Clear alpha channel value (`1.0` for opaque targets, `0.0` for transparent).
    pub clear_alpha: f64,
}

impl Default for OffscreenRenderRequest {
    fn default() -> Self {
        Self {
            scale_override: None,
            clear_alpha: 1.0,
        }
    }
}

/// Timing breakdown for a synchronous offscreen GPU render and readback.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OffscreenFrameTiming {
    /// Duration of CPU layout, prepaint, and paint (`testing_draw_now`), in nanoseconds.
    pub cpu_draw_ns: u64,
    /// Duration of Metal command encoding (render pass, optional compositor passes, and blit), in nanoseconds.
    pub metal_encode_ns: u64,
    /// Duration spent waiting for GPU command buffer completion, in nanoseconds.
    pub gpu_complete_ns: u64,
    /// Duration of CPU readback and BGRA-to-RGBA pixel copy, in nanoseconds.
    pub blit_readback_ns: u64,
}

/// Result of offscreen GPU rendering read back into tightly packed RGBA8 pixels.
#[derive(Debug, Clone)]
pub struct OffscreenFrame {
    /// Monotonic identifier of the logical frame whose `Scene` was rendered.
    pub frame_id: u64,
    /// Physical pixel width of the rendered texture.
    pub width: u32,
    /// Physical pixel height of the rendered texture.
    pub height: u32,
    /// Scale factor used to rasterize the frame.
    pub scale_factor: f32,
    /// Tightly packed `RGBA8` pixel buffer (`width * height * 4` bytes).
    pub rgba_pixels: Vec<u8>,
    /// Stage-by-stage timing breakdown for the offscreen frame capture.
    pub timing: OffscreenFrameTiming,
}

/// Structured diagnostic error returned when offscreen GPU rendering encounters an
/// unsupported or invalid `raster_compositor_surfaces` entry instead of silently dropping it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "offscreen Metal readback cannot composite raster_compositor_surfaces[{surface_index}] (compositor_id={compositor_id}): {reason}"
)]
pub struct OffscreenUnsupportedSurfaceError {
    /// Zero-based index of the unsupported compositor surface in `scene.raster_compositor_surfaces`.
    pub surface_index: usize,
    /// Identifier of the surface's [`crate::RasterCompositorTransformHandle`].
    pub compositor_id: u64,
    /// Human-readable reason explaining why the surface could not be composited offscreen.
    pub reason: String,
}

/// Result of dispatching a [`crate::PlatformInput`] event through [`crate::Window::testing_dispatch_input`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TestingDispatchResult {
    /// Whether the event continued propagating after handlers executed.
    pub propagate: bool,
    /// Whether any handler prevented the default action for this event.
    pub default_prevented: bool,
}

/// Queries the current macOS `NSApplication` activation policy.
#[cfg(target_os = "macos")]
pub fn testing_current_activation_policy() -> MacActivationPolicy {
    use cocoa::appkit::NSApplicationActivationPolicy;
    use cocoa::base::id;
    use objc::{class, msg_send, sel, sel_impl};

    // SAFETY: `sharedApplication` and `activationPolicy` are standard AppKit queries on the main thread.
    let policy: NSApplicationActivationPolicy = unsafe {
        let app: id = msg_send![class!(NSApplication), sharedApplication];
        msg_send![app, activationPolicy]
    };
    match policy {
        NSApplicationActivationPolicy::NSApplicationActivationPolicyProhibited => {
            MacActivationPolicy::Prohibited
        }
        _ => MacActivationPolicy::Regular,
    }
}
