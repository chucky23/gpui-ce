//! Opt-in hooks for automated UI inspection, non-activating background execution,
//! and offscreen GPU frame readback.

use crate::{Bounds, HitboxId, Pixels, Size};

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
    /// Flattened list of semantic and selector-annotated nodes in paint order.
    pub nodes: Vec<TestingSemanticNode>,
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
