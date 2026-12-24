use crate::{
    AnyElement, App, BackgroundTag, Element, ElementId, Fill, GlobalElementId, Hsla,
    InspectorElementId, IntoElement, LayoutId, Radians, Rgba, Style, Window,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

/// Analytical damped harmonic oscillator (spring) parameters.
///
/// Uses closed-form evaluation rather than Euler stepping so large time jumps
/// (including `Window::testing_advance_animation_clock` or system sleep) remain
/// unconditionally stable and allocation-free.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Spring {
    /// Spring stiffness coefficient `k` (higher values respond faster).
    pub stiffness: f32,
    /// Viscous damping coefficient `c` (higher values reduce oscillation).
    pub damping: f32,
    /// Attached mass `m` (must be positive).
    pub mass: f32,
    /// Settlement precision threshold for displacement from target.
    pub precision: f32,
}

impl Default for Spring {
    fn default() -> Self {
        Self::default_preset()
    }
}

impl Spring {
    /// Creates a spring with unit mass (`1.0`) and default precision (`0.001`).
    pub const fn new(stiffness: f32, damping: f32) -> Self {
        Self {
            stiffness,
            damping,
            mass: 1.0,
            precision: 0.001,
        }
    }

    /// Creates a spring with explicit mass and default precision (`0.001`).
    pub const fn with_mass(stiffness: f32, damping: f32, mass: f32) -> Self {
        Self {
            stiffness,
            damping,
            mass,
            precision: 0.001,
        }
    }

    /// Sets the settlement precision threshold.
    pub const fn with_precision(mut self, precision: f32) -> Self {
        self.precision = precision;
        self
    }

    /// Fast, crisp spring suitable for controls and micro-interactions.
    pub const fn snappy() -> Self {
        Self::new(400.0, 30.0)
    }

    /// Balanced general-purpose spring.
    pub const fn default_preset() -> Self {
        Self::new(200.0, 20.0)
    }

    /// Heavier spring for large panels or card landing.
    pub const fn heavy() -> Self {
        Self::with_mass(300.0, 35.0, 2.0)
    }

    /// Underdamped playful spring with noticeable overshoot.
    pub const fn bouncy() -> Self {
        Self::new(300.0, 15.0)
    }

    /// Soft, slow spring for gentle motion.
    pub const fn gentle() -> Self {
        Self::new(120.0, 18.0)
    }

    /// Evaluates `(displacement_from_target, velocity)` at `elapsed_secs >= 0`
    /// given initial displacement `x0` and initial velocity `v0`.
    pub fn evaluate(&self, x0: f32, v0: f32, elapsed_secs: f32) -> (f32, f32) {
        if !elapsed_secs.is_finite() || elapsed_secs <= 0.0 {
            return (x0, v0);
        }
        let m = self.mass.max(1e-4);
        let k = self.stiffness.max(1e-4);
        let c = self.damping.max(0.0);

        let omega0 = (k / m).sqrt();
        let zeta = c / (2.0 * (k * m).sqrt());
        let t = elapsed_secs;

        let (x, v) = if zeta < 1.0 - 1e-5 {
            // Недодемпфированный режим (с затухающими колебаниями).
            let omega_d = omega0 * (1.0 - zeta * zeta).sqrt();
            let decay = (-zeta * omega0 * t).exp();
            if decay < 1e-12 {
                return (0.0, 0.0);
            }
            let a = x0;
            let b = (v0 + zeta * omega0 * x0) / omega_d;
            let (sin_wt, cos_wt) = (omega_d * t).sin_cos();
            let x = decay * (a * cos_wt + b * sin_wt);
            let v = decay
                * ((b * omega_d - a * zeta * omega0) * cos_wt
                    - (a * omega_d + b * zeta * omega0) * sin_wt);
            (x, v)
        } else if (zeta - 1.0).abs() <= 1e-5 {
            // Критическое демпфирование.
            let decay = (-omega0 * t).exp();
            if decay < 1e-12 {
                return (0.0, 0.0);
            }
            let a = x0;
            let b = v0 + omega0 * x0;
            let x = decay * (a + b * t);
            let v = decay * (b - omega0 * (a + b * t));
            (x, v)
        } else {
            // Передемпфированный режим.
            let root = (zeta * zeta - 1.0).sqrt();
            let r1 = -omega0 * (zeta - root);
            let r2 = -omega0 * (zeta + root);
            let denom = r1 - r2;
            let c1 = (v0 - r2 * x0) / denom;
            let c2 = (r1 * x0 - v0) / denom;
            let e1 = (r1 * t).exp();
            let e2 = (r2 * t).exp();
            let x = c1 * e1 + c2 * e2;
            let v = c1 * r1 * e1 + c2 * r2 * e2;
            (x, v)
        };

        if !x.is_finite() || !v.is_finite() {
            (0.0, 0.0)
        } else {
            (x, v)
        }
    }

    /// Evaluates normalized progress from `0.0` toward `1.0` at `elapsed_secs`.
    pub fn progress(&self, elapsed_secs: f32) -> f32 {
        let (displacement, _) = self.evaluate(-1.0, 0.0, elapsed_secs);
        1.0 + displacement
    }

    /// Returns whether the oscillator has settled within its precision threshold.
    pub fn is_settled(&self, displacement: f32, velocity: f32) -> bool {
        let eps = self.precision.max(1e-5);
        displacement.abs() <= eps && velocity.abs() <= eps * 10.0
    }

    /// Converts this spring into an easing closure sampled over `duration` for use with [`crate::Animation`].
    pub fn into_easing(self, duration: Duration) -> impl Fn(f32) -> f32 + 'static {
        let total_secs = duration.as_secs_f32().max(1e-4);
        move |delta| {
            if delta >= 1.0 {
                1.0
            } else if delta <= 0.0 {
                0.0
            } else {
                self.progress(delta * total_secs)
            }
        }
    }
}

/// Timing function used by a declarative [`Transition`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub enum TransitionTiming {
    /// Constant velocity interpolation.
    Linear,
    /// Decelerating curve (`cubic-bezier(0.0, 0.0, 0.2, 1.0)`).
    #[default]
    EaseOut,
    /// Accelerating curve (`cubic-bezier(0.4, 0.0, 1.0, 1.0)`).
    EaseIn,
    /// Symmetric ease-in-out curve.
    EaseInOut,
    /// Slight overshoot on arrival (`cubic-bezier(0.34, 1.56, 0.64, 1.0)`).
    EaseOutBack,
    /// Custom cubic Bezier curve `(x1, y1, x2, y2)`.
    CubicBezier(f32, f32, f32, f32),
    /// Physics-based analytical [`Spring`].
    Spring(Spring),
}

impl TransitionTiming {
    /// Evaluates the timing function at normalized progress `t` in `[0.0, 1.0]`.
    pub fn sample(self, t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        match self {
            Self::Linear => t,
            Self::EaseOut => sample_cubic_bezier(0.0, 0.0, 0.2, 1.0, t),
            Self::EaseIn => sample_cubic_bezier(0.4, 0.0, 1.0, 1.0, t),
            Self::EaseInOut => sample_cubic_bezier(0.4, 0.0, 0.2, 1.0, t),
            Self::EaseOutBack => sample_cubic_bezier(0.34, 1.56, 0.64, 1.0, t),
            Self::CubicBezier(x1, y1, x2, y2) => sample_cubic_bezier(x1, y1, x2, y2, t),
            Self::Spring(spring) => spring.progress(t),
        }
    }
}

fn sample_cubic_bezier(x1: f32, y1: f32, x2: f32, y2: f32, x: f32) -> f32 {
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    // Находим параметр кривой u по заданному x (Ньютон + бисекция для монотонности).
    let mut lo = 0.0_f32;
    let mut hi = 1.0_f32;
    let mut u = x;
    for _ in 0..8 {
        let inv = 1.0 - u;
        let bx = 3.0 * inv * inv * u * x1 + 3.0 * inv * u * u * x2 + u * u * u;
        let err = bx - x;
        if err.abs() < 1e-5 {
            break;
        }
        if err < 0.0 {
            lo = u;
        } else {
            hi = u;
        }
        let dbx = 3.0 * inv * inv * x1 + 6.0 * inv * u * (x2 - x1) + 3.0 * u * u * (1.0 - x2);
        if dbx.abs() > 1e-5 {
            let next = u - err / dbx;
            if next > lo && next < hi {
                u = next;
                continue;
            }
        }
        u = 0.5 * (lo + hi);
    }
    let inv = 1.0 - u;
    3.0 * inv * inv * u * y1 + 3.0 * inv * u * u * y2 + u * u * u
}

/// Property group animated by a declarative [`Transition`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize, JsonSchema)]
pub enum TransitionProperty {
    /// All supported paint-time properties (colors, opacity, transform).
    All,
    /// Background, border, text, and ring colors.
    Colors,
    /// Element background solid color.
    Background,
    /// Element border color.
    BorderColor,
    /// Text foreground color.
    TextColor,
    /// Outer and inset ring colors.
    RingColor,
    /// Element opacity.
    Opacity,
    /// Element `scale` and `rotation`.
    Transform,
}

impl TransitionProperty {
    fn matches(self, target: Self) -> bool {
        self == Self::All
            || self == target
            || (self == Self::Colors
                && matches!(
                    target,
                    Self::Background | Self::BorderColor | Self::TextColor | Self::RingColor
                ))
    }
}

/// Declarative transition rule attached to a [`Style`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Transition {
    /// Property group affected by this transition.
    pub property: TransitionProperty,
    /// Duration of timed transitions (unused for [`TransitionTiming::Spring`]).
    pub duration: Duration,
    /// Delay before interpolation starts.
    pub delay: Duration,
    /// Timing curve or spring physics.
    pub timing: TransitionTiming,
}

impl Transition {
    /// Creates a new transition with [`TransitionTiming::EaseOut`] and zero delay.
    pub const fn new(property: TransitionProperty, duration: Duration) -> Self {
        Self {
            property,
            duration,
            delay: Duration::ZERO,
            timing: TransitionTiming::EaseOut,
        }
    }

    /// Creates a spring-driven transition for `property`.
    pub const fn spring(property: TransitionProperty, spring: Spring) -> Self {
        Self {
            property,
            duration: Duration::ZERO,
            delay: Duration::ZERO,
            timing: TransitionTiming::Spring(spring),
        }
    }

    /// Sets the timing function.
    pub const fn with_timing(mut self, timing: TransitionTiming) -> Self {
        self.timing = timing;
        self
    }

    /// Sets the delay before interpolation begins.
    pub const fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    /// Uses [`TransitionTiming::EaseOut`].
    pub const fn ease_out(mut self) -> Self {
        self.timing = TransitionTiming::EaseOut;
        self
    }

    /// Uses [`TransitionTiming::EaseIn`].
    pub const fn ease_in(mut self) -> Self {
        self.timing = TransitionTiming::EaseIn;
        self
    }

    /// Uses [`TransitionTiming::EaseInOut`].
    pub const fn ease_in_out(mut self) -> Self {
        self.timing = TransitionTiming::EaseInOut;
        self
    }

    /// Uses [`TransitionTiming::Linear`].
    pub const fn linear(mut self) -> Self {
        self.timing = TransitionTiming::Linear;
        self
    }
}

/// Collection of declarative [`Transition`] rules stored boxed on [`Style`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Transitions(pub Vec<Transition>);

impl Transitions {
    /// Returns the most specific matching transition rule for `property`.
    pub fn for_property(&self, property: TransitionProperty) -> Option<Transition> {
        self.0
            .iter()
            .rev()
            .find(|transition| transition.property.matches(property))
            .copied()
    }
}

#[derive(Clone, Copy, Debug)]
enum ClockSample {
    Wall(Instant),
    #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
    Virtual(Duration),
}

impl ClockSample {
    fn now(window: &Window) -> Self {
        #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
        if let Some(virtual_now) = window.testing_animation_clock() {
            return Self::Virtual(virtual_now);
        }
        let _ = window;
        Self::Wall(Instant::now())
    }

    fn elapsed_since(self, earlier: Self) -> Duration {
        match (self, earlier) {
            (Self::Wall(now), Self::Wall(start)) => now.saturating_duration_since(start),
            #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
            (Self::Virtual(now), Self::Virtual(start)) => now.saturating_sub(start),
            #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
            _ => Duration::ZERO,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ScalarChannel {
    from: f32,
    current: f32,
    target: f32,
    velocity: f32,
    started_at: ClockSample,
    active: bool,
}

impl ScalarChannel {
    fn update(
        slot: &mut Option<Self>,
        target: f32,
        rule: Option<Transition>,
        now: ClockSample,
        reduced_motion: bool,
    ) -> (f32, bool) {
        let Some(rule) = rule else {
            *slot = Some(Self {
                from: target,
                current: target,
                target,
                velocity: 0.0,
                started_at: now,
                active: false,
            });
            return (target, false);
        };

        let Some(channel) = slot.as_mut() else {
            *slot = Some(Self {
                from: target,
                current: target,
                target,
                velocity: 0.0,
                started_at: now,
                active: false,
            });
            return (target, false);
        };

        if reduced_motion {
            channel.from = target;
            channel.current = target;
            channel.target = target;
            channel.velocity = 0.0;
            channel.active = false;
            return (target, false);
        }

        if (channel.target - target).abs() > 1e-5 {
            // Прерываемое перенацеливание: стартуем от текущего значения и скорости.
            channel.from = channel.current;
            channel.target = target;
            channel.started_at = now;
            channel.active = true;
        }

        if !channel.active {
            return (channel.target, false);
        }

        let total_elapsed = now.elapsed_since(channel.started_at);
        if total_elapsed < rule.delay {
            return (channel.current, true);
        }
        let elapsed = total_elapsed - rule.delay;

        match rule.timing {
            TransitionTiming::Spring(spring) => {
                let x0 = channel.from - channel.target;
                let (displacement, velocity) =
                    spring.evaluate(x0, channel.velocity, elapsed.as_secs_f32());
                if spring.is_settled(displacement, velocity) {
                    channel.current = channel.target;
                    channel.velocity = 0.0;
                    channel.active = false;
                } else {
                    channel.current = channel.target + displacement;
                    channel.velocity = velocity;
                }
            }
            timing => {
                let duration_secs = rule.duration.as_secs_f32();
                if duration_secs <= 0.0 || elapsed >= rule.duration {
                    channel.current = channel.target;
                    channel.velocity = 0.0;
                    channel.active = false;
                } else {
                    let progress = timing.sample(elapsed.as_secs_f32() / duration_secs);
                    channel.current = channel.from + (channel.target - channel.from) * progress;
                }
            }
        }

        (channel.current, channel.active)
    }
}

#[derive(Clone, Copy, Debug)]
struct ColorChannel {
    from: Rgba,
    current: Rgba,
    target: Rgba,
    started_at: ClockSample,
    active: bool,
}

impl ColorChannel {
    fn update(
        slot: &mut Option<Self>,
        target_hsla: Hsla,
        rule: Option<Transition>,
        now: ClockSample,
        reduced_motion: bool,
    ) -> (Hsla, bool) {
        let target: Rgba = target_hsla.into();
        let Some(rule) = rule else {
            *slot = Some(Self {
                from: target,
                current: target,
                target,
                started_at: now,
                active: false,
            });
            return (target_hsla, false);
        };

        let Some(channel) = slot.as_mut() else {
            *slot = Some(Self {
                from: target,
                current: target,
                target,
                started_at: now,
                active: false,
            });
            return (target_hsla, false);
        };

        if reduced_motion {
            channel.from = target;
            channel.current = target;
            channel.target = target;
            channel.active = false;
            return (target_hsla, false);
        }

        if rgba_diff(channel.target, target) > 1e-4 {
            channel.from = channel.current;
            channel.target = target;
            channel.started_at = now;
            channel.active = true;
        }

        if !channel.active {
            return (target_hsla, false);
        }

        let total_elapsed = now.elapsed_since(channel.started_at);
        if total_elapsed < rule.delay {
            return (channel.current.into(), true);
        }
        let elapsed = total_elapsed - rule.delay;

        let progress = match rule.timing {
            TransitionTiming::Spring(spring) => {
                let (displacement, velocity) = spring.evaluate(-1.0, 0.0, elapsed.as_secs_f32());
                if spring.is_settled(displacement, velocity) {
                    channel.current = channel.target;
                    channel.active = false;
                    return (target_hsla, false);
                }
                (1.0 + displacement).clamp(0.0, 1.0)
            }
            timing => {
                let duration_secs = rule.duration.as_secs_f32();
                if duration_secs <= 0.0 || elapsed >= rule.duration {
                    channel.current = channel.target;
                    channel.active = false;
                    return (target_hsla, false);
                }
                timing
                    .sample(elapsed.as_secs_f32() / duration_secs)
                    .clamp(0.0, 1.0)
            }
        };

        channel.current = lerp_rgba_premultiplied(channel.from, channel.target, progress);
        (channel.current.into(), true)
    }
}

fn rgba_diff(a: Rgba, b: Rgba) -> f32 {
    (a.r - b.r)
        .abs()
        .max((a.g - b.g).abs())
        .max((a.b - b.b).abs())
        .max((a.a - b.a).abs())
}

fn lerp_rgba_premultiplied(from: Rgba, to: Rgba, t: f32) -> Rgba {
    let a = from.a + (to.a - from.a) * t;
    if a <= 1e-5 {
        return Rgba {
            r: to.r,
            g: to.g,
            b: to.b,
            a: 0.0,
        };
    }
    let pr = from.r * from.a + (to.r * to.a - from.r * from.a) * t;
    let pg = from.g * from.a + (to.g * to.a - from.g * from.a) * t;
    let pb = from.b * from.a + (to.b * to.a - from.b * from.a) * t;
    Rgba {
        r: (pr / a).clamp(0.0, 1.0),
        g: (pg / a).clamp(0.0, 1.0),
        b: (pb / a).clamp(0.0, 1.0),
        a: a.clamp(0.0, 1.0),
    }
}

/// Per-element runtime state driving declarative [`Style`] transitions.
#[derive(Default)]
pub(crate) struct StyleTransitionState {
    background: Option<ColorChannel>,
    border_color: Option<ColorChannel>,
    text_color: Option<ColorChannel>,
    ring_color: Option<ColorChannel>,
    inset_ring_color: Option<ColorChannel>,
    opacity: Option<ScalarChannel>,
    scale: Option<ScalarChannel>,
    rotation: Option<ScalarChannel>,
}

impl StyleTransitionState {
    /// Applies any active transitions in `style.transitions` to `style`, returning `true`
    /// while at least one property is still animating.
    pub(crate) fn apply(&mut self, style: &mut Style, window: &Window, cx: &App) -> bool {
        let Some(transitions) = style.transitions.as_deref() else {
            return false;
        };

        #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
        let testing_reduced = window.testing_reduced_motion();
        #[cfg(not(any(test, feature = "test-support", feature = "testing-hooks")))]
        let testing_reduced = false;
        let reduced_motion = cx.reduce_motion() || testing_reduced;
        let now = ClockSample::now(window);
        let mut any_active = false;

        // Background (только для однотонной заливки — градиенты и паттерны не интерполируем).
        if let Some(rule) = transitions.for_property(TransitionProperty::Background) {
            let target_bg = match style.background.as_ref().and_then(Fill::color) {
                Some(bg) if bg.tag == BackgroundTag::Solid => Some(bg.solid),
                None => Some(Hsla::transparent_black()),
                Some(_) => None,
            };
            if let Some(target_color) = target_bg {
                let (color, active) = ColorChannel::update(
                    &mut self.background,
                    target_color,
                    Some(rule),
                    now,
                    reduced_motion,
                );
                any_active |= active;
                if active || style.background.is_some() {
                    style.background = Some(Fill::Color(color.into()));
                }
            }
        }

        if let Some(rule) = transitions.for_property(TransitionProperty::BorderColor) {
            let target = style.border_color.unwrap_or_else(Hsla::transparent_black);
            let (color, active) = ColorChannel::update(
                &mut self.border_color,
                target,
                Some(rule),
                now,
                reduced_motion,
            );
            any_active |= active;
            if active || style.border_color.is_some() {
                style.border_color = Some(color);
            }
        }

        if let Some(rule) = transitions.for_property(TransitionProperty::TextColor)
            && let Some(target) = style.text.color
        {
            let (color, active) = ColorChannel::update(
                &mut self.text_color,
                target,
                Some(rule),
                now,
                reduced_motion,
            );
            any_active |= active;
            style.text.color = Some(color);
        }

        if let Some(rule) = transitions.for_property(TransitionProperty::RingColor) {
            let target_ring = style.ring.color.unwrap_or_else(Hsla::transparent_black);
            let (ring_color, ring_active) = ColorChannel::update(
                &mut self.ring_color,
                target_ring,
                Some(rule),
                now,
                reduced_motion,
            );
            any_active |= ring_active;
            if ring_active || style.ring.color.is_some() {
                style.ring.color = Some(ring_color);
            }

            let target_inset = style
                .inset_ring
                .color
                .unwrap_or_else(Hsla::transparent_black);
            let (inset_color, inset_active) = ColorChannel::update(
                &mut self.inset_ring_color,
                target_inset,
                Some(rule),
                now,
                reduced_motion,
            );
            any_active |= inset_active;
            if inset_active || style.inset_ring.color.is_some() {
                style.inset_ring.color = Some(inset_color);
            }
        }

        if let Some(rule) = transitions.for_property(TransitionProperty::Opacity) {
            let target = style.opacity.unwrap_or(1.0);
            let (value, active) =
                ScalarChannel::update(&mut self.opacity, target, Some(rule), now, reduced_motion);
            any_active |= active;
            if active || style.opacity.is_some() {
                style.opacity = Some(value.clamp(0.0, 1.0));
            }
        }

        if let Some(rule) = transitions.for_property(TransitionProperty::Transform) {
            let target_scale = style.scale.unwrap_or(1.0);
            let (scale, scale_active) = ScalarChannel::update(
                &mut self.scale,
                target_scale,
                Some(rule),
                now,
                reduced_motion,
            );
            any_active |= scale_active;
            if scale_active || style.scale.is_some() {
                style.scale = Some(scale);
            }

            let target_rot = style.rotation.map(|angle| angle.0).unwrap_or(0.0);
            let (rot, rot_active) = ScalarChannel::update(
                &mut self.rotation,
                target_rot,
                Some(rule),
                now,
                reduced_motion,
            );
            any_active |= rot_active;
            if rot_active || style.rotation.is_some() {
                style.rotation = Some(Radians(rot));
            }
        }

        any_active
    }
}

/// Extension trait adding analytical spring animation to any [`IntoElement`].
pub trait SpringAnimationExt {
    /// Animates this element from `0.0` toward `1.0` using analytical [`Spring`] physics,
    /// wired into `testing_animation_clock`, `reduced_motion`, and `testing_active_animations`.
    fn with_spring(
        self,
        id: impl Into<ElementId>,
        spring: Spring,
        animator: impl Fn(Self, f32) -> Self + 'static,
    ) -> SpringAnimationElement<Self>
    where
        Self: Sized,
    {
        SpringAnimationElement {
            id: id.into(),
            element: Some(self),
            spring,
            animator: Box::new(animator),
        }
    }
}

impl<E: IntoElement + 'static> SpringAnimationExt for E {}

/// An element wrapper driven by an analytical [`Spring`].
pub struct SpringAnimationElement<E> {
    id: ElementId,
    element: Option<E>,
    spring: Spring,
    animator: Box<dyn Fn(E, f32) -> E + 'static>,
}

struct SpringElementState {
    started_at: ClockSample,
}

impl<E: IntoElement + 'static> IntoElement for SpringAnimationElement<E> {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl<E: IntoElement + 'static> Element for SpringAnimationElement<E> {
    type RequestLayoutState = AnyElement;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        window.with_element_state(global_id.unwrap(), |state, window| {
            let now = ClockSample::now(window);
            let state = state.unwrap_or(SpringElementState { started_at: now });

            #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
            let testing_reduced = window.testing_reduced_motion();
            #[cfg(not(any(test, feature = "test-support", feature = "testing-hooks")))]
            let testing_reduced = false;

            let (value, done) = if cx.reduce_motion() || testing_reduced {
                (1.0, true)
            } else {
                let elapsed = now.elapsed_since(state.started_at).as_secs_f32();
                let (displacement, velocity) = self.spring.evaluate(-1.0, 0.0, elapsed);
                if self.spring.is_settled(displacement, velocity) {
                    (1.0, true)
                } else {
                    (1.0 + displacement, false)
                }
            };

            let element = self.element.take().expect("should only be called once");
            let mut element = (self.animator)(element, value).into_any_element();

            if !done {
                window.request_animation_frame();
                #[cfg(feature = "testing-hooks")]
                window
                    .next_frame
                    .testing_active_animations
                    .push((format!("{:?}", self.id), false));
            }

            ((element.request_layout(window, cx), element), state)
        })
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: crate::Bounds<crate::Pixels>,
        element: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        element.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: crate::Bounds<crate::Pixels>,
        element: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        element.paint(window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Context, InteractiveElement, Render, Styled, TestAppContext, VisualTestContext, blue, div,
        px, red,
    };

    #[test]
    fn analytical_spring_settles_and_handles_large_time_jumps() {
        for spring in [
            Spring::snappy(),
            Spring::default_preset(),
            Spring::heavy(),
            Spring::bouncy(),
            Spring::gentle(),
            Spring::new(100.0, 20.0), // критическое демпфирование (zeta = 1.0)
            Spring::new(100.0, 40.0), // передемпфирование (zeta = 2.0)
        ] {
            let (x0, _) = spring.evaluate(-1.0, 0.0, 0.0);
            assert!((x0 + 1.0).abs() < 1e-5);

            // Огромный скачок времени не должен давать NaN или уход в бесконечность.
            let (x_far, v_far) = spring.evaluate(-1.0, 0.0, 100.0);
            assert!(x_far.is_finite() && v_far.is_finite());
            assert!(spring.is_settled(x_far, v_far));
        }
    }

    struct TransitionView {
        active: bool,
    }

    impl Render for TransitionView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .id("animated-box")
                .size(px(100.))
                .bg(if self.active { blue() } else { red() })
                .opacity(if self.active { 1.0 } else { 0.2 })
                .scale(if self.active { 1.0 } else { 0.95 })
                .transition_all(Duration::from_millis(200))
        }
    }

    #[crate::test]
    fn declarative_transitions_follow_testing_animation_clock_and_reduced_motion(
        cx: &mut TestAppContext,
    ) {
        let window = cx.add_window(|_, _| TransitionView { active: false });
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.update(|window, _| window.testing_advance_animation_clock(Duration::ZERO));
        cx.run_until_parked();

        // Переключаем состояние: в момент t=0 начинается переход, на t=100ms — промежуточное значение.
        window
            .update(&mut cx, |view, _window, cx| {
                view.active = true;
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();

        cx.update(|window, _| window.testing_advance_animation_clock(Duration::from_millis(100)));
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.update(|window, _| {
            let quad = window.rendered_frame.scene.quads.first().expect("box quad");
            // В середине перехода цвет не равен ни чистому red, ни чистому blue.
            assert_ne!(quad.background.solid, red());
            assert_ne!(quad.background.solid, blue());
            assert!(quad.background.solid.a > 0.25 && quad.background.solid.a < 0.99);
        });

        // После завершения 200ms переход фиксируется в целевом значении.
        cx.update(|window, _| window.testing_advance_animation_clock(Duration::from_millis(150)));
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.update(|window, _| {
            let quad = window.rendered_frame.scene.quads.first().expect("box quad");
            assert_eq!(quad.background.solid, blue());
        });

        // При `testing_reduced_motion(true)` новое переключение завершается мгновенно на первом кадре.
        cx.update(|window, _| window.testing_set_reduced_motion(true));
        window
            .update(&mut cx, |view, _window, cx| {
                view.active = false;
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        cx.update(|window, _| {
            let quad = window.rendered_frame.scene.quads.first().expect("box quad");
            assert!((quad.background.solid.a - 0.2).abs() < 1e-3);
        });
    }
}
