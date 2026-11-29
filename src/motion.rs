//! Transitions run on the UI thread: JS declares them once in a node's paint, and Rust animates every
//! frame without calling JS. A property animates from what is on screen to its new target, as a CSS
//! transition does, so a change in the middle of an animation turns around smoothly.
//!
//! A `spring` transition is a damped oscillator solved in closed form. It keeps its velocity when the target
//! changes in mid-flight, like GPUI's `with_spring`. `Easing::Spring` stays the sampled `linear()` curve.
use crate::tree::{self, Easing, Keyframe, Property, Spring, Transition};
use std::collections::{HashMap, HashSet};

/// The React Bits stepper spring: CSS `linear()` with 29 evenly spaced samples.
const SPRING: [f32; 29] = [
    0., 0.0603, 0.2033, 0.3821, 0.5633, 0.7258, 0.8584, 0.9574, 1.0242, 1.0634, 1.0809, 1.0828,
    1.0747, 1.0613, 1.046, 1.0313, 1.0186, 1.0085, 1.0012, 0.9965, 0.994, 0.9931, 0.9933, 0.9941,
    0.9953, 0.9966, 0.9978, 0.9988, 1.,
];

/// An animatable value: a number, a straight RGBA color in 0–255, or four unclamped floats (e.g. corner radii).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Value {
    Number(f32),
    Color([f32; 4]),
    Quad([f32; 4]),
}
impl Value {
    pub fn color(rgba: u32) -> Self {
        Value::Color(rgba.to_be_bytes().map(f32::from))
    }
    pub fn number(self) -> f32 {
        match self {
            Value::Number(v) => v,
            Value::Color(_) | Value::Quad(_) => 0.,
        }
    }
    pub fn rgba(self) -> [f32; 4] {
        match self {
            Value::Color(c) => c,
            Value::Number(_) | Value::Quad(_) => [0.; 4],
        }
    }
    pub fn quad(self) -> [f32; 4] {
        match self {
            Value::Quad(q) => q,
            Value::Number(v) => [v; 4],
            Value::Color(_) => [0.; 4],
        }
    }
    /// The floats a spring moves: one for a number, four for a color or a quad.
    fn lanes(self) -> [f32; 4] {
        match self {
            Value::Number(v) => [v, 0., 0., 0.],
            Value::Color(c) | Value::Quad(c) => c,
        }
    }
    /// The same kind of value with `lanes` in place. A color clamps to 0–255, as `mix` does.
    fn with_lanes(self, lanes: [f32; 4]) -> Value {
        match self {
            Value::Number(_) => Value::Number(lanes[0]),
            Value::Color(_) => Value::Color(lanes.map(|c| c.clamp(0., 255.))),
            Value::Quad(_) => Value::Quad(lanes),
        }
    }
    /// A spring velocity `v` (units per second) for a value of this kind: only lane 0 of a number moves.
    fn velocity_lanes(self, v: f32) -> [f32; 4] {
        match self {
            Value::Number(_) => [v, 0., 0., 0.],
            Value::Color(_) | Value::Quad(_) => [v; 4],
        }
    }
    fn mix(self, to: Value, t: f32) -> Value {
        match (self, to) {
            (Value::Number(a), Value::Number(b)) => Value::Number(a + (b - a) * t),
            // Colors overshoot with the spring too, but a channel never leaves its range.
            (Value::Color(a), Value::Color(b)) => Value::Color(std::array::from_fn(|i| {
                (a[i] + (b[i] - a[i]) * t).clamp(0., 255.)
            })),
            (Value::Quad(a), Value::Quad(b)) => {
                Value::Quad(std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t))
            }
            _ => to,
        }
    }
}

/// Eased progress for a time fraction `t` in 0–1.
pub fn ease(transition: &Transition, t: f32) -> f32 {
    let eased = timing(transition.easing, transition.bezier, t);
    // A keyframe at `hold`: the value stays at its start until the eased progress reaches it.
    if transition.hold > 0. && transition.hold < 1. {
        ((eased - transition.hold) / (1. - transition.hold)).max(0.)
    } else {
        eased
    }
}

/// The timing curve `easing` at a time fraction `t` in 0–1; `points` are for `Easing::Bezier`.
fn timing(easing: Easing, points: Option<[f32; 4]>, t: f32) -> f32 {
    let t = t.clamp(0., 1.);
    match easing {
        Easing::Linear => t,
        Easing::Ease => bezier([0.25, 0.1, 0.25, 1.], t),
        Easing::EaseOut => bezier([0., 0., 0.58, 1.], t),
        Easing::EaseInOut => bezier([0.42, 0., 0.58, 1.], t),
        Easing::Bezier => bezier(points.unwrap_or([0., 0., 1., 1.]), t),
        Easing::Spring => {
            let at = t * (SPRING.len() - 1) as f32;
            let i = (at as usize).min(SPRING.len() - 2);
            SPRING[i] + (SPRING[i + 1] - SPRING[i]) * (at - i as f32)
        }
    }
}

/// CSS `cubic-bezier(x1, y1, x2, y2)` at time `t`: solve x(s) = t, then return y(s).
fn bezier([x1, y1, x2, y2]: [f32; 4], t: f32) -> f32 {
    let curve = |a: f32, b: f32, s: f32| {
        let u = 1. - s;
        3. * u * u * s * a + 3. * u * s * s * b + s * s * s
    };
    let (mut low, mut high) = (0_f32, 1_f32);
    for _ in 0..32 {
        let mid = (low + high) / 2.;
        if curve(x1, x2, mid) < t {
            low = mid;
        } else {
            high = mid;
        }
    }
    curve(y1, y2, (low + high) / 2.)
}

/// Longest a spring may run before it is forced to rest, measured after its delay.
const SPRING_CAP_MS: f64 = 10_000.;

/// Displacement `x` and velocity `v` of a damped spring after `t` seconds, from displacement `x0` and velocity
/// `v0`. Closed form for the under-, critically and over-damped cases, computed in f64.
pub(crate) fn spring_state(spring: &Spring, x0: f64, v0: f64, t: f64) -> (f64, f64) {
    let k = f64::from(spring.stiffness);
    let m = f64::from(spring.mass);
    let w2 = k / m; // ω0², the squared natural frequency
    let g = f64::from(spring.damping) / (2. * m); // γ, the decay rate
    let disc = g * g - w2; // γ² − ω0²: negative when under-damped
    if disc.abs() <= 1e-9 * (g * g + w2) {
        // Critically damped: x = e^(−γt)(x0 + Bt) with B = v0 + γx0.
        let e = (-g * t).exp();
        let b = v0 + g * x0;
        (e * (x0 + b * t), e * (v0 - g * b * t))
    } else if disc < 0. {
        // Under-damped: a decaying cosine at ωd = √(ω0² − γ²).
        let wd = (-disc).sqrt();
        let e = (-g * t).exp();
        let (sin, cos) = (wd * t).sin_cos();
        (
            e * (x0 * cos + (v0 + g * x0) / wd * sin),
            e * (v0 * cos - (g * v0 + w2 * x0) / wd * sin),
        )
    } else {
        // Over-damped: two real roots. s1 = −ω0²/(γ + r) avoids the cancellation of −γ + r.
        let r = disc.sqrt();
        let s1 = -w2 / (g + r);
        let s2 = -(g + r);
        let a = (v0 - s2 * x0) / (s1 - s2);
        let b = x0 - a;
        let (e1, e2) = ((s1 * t).exp(), (s2 * t).exp());
        (a * e1 + b * e2, a * s1 * e1 + b * s2 * e2)
    }
}

/// Whether a spring with displacement `x` and velocity `v` is at rest.
fn spring_rests(spring: &Spring, x: f64, v: f64) -> bool {
    let rest = f64::from(spring.rest_delta);
    x.abs() < rest && v.abs() < rest
}

/// A spring that leaves `from` at its own velocity, `ms` after it starts, on its way to `to`: its value, or
/// `None` once it is at rest. Used by exits, which start from rest.
pub(crate) fn spring_rest_value(spring: &Spring, from: f32, to: f32, ms: f64) -> Option<f32> {
    if ms >= SPRING_CAP_MS {
        return None;
    }
    let (x, v) = spring_state(
        spring,
        f64::from(from) - f64::from(to),
        f64::from(spring.velocity),
        ms.max(0.) / 1000.,
    );
    (!spring_rests(spring, x, v)).then_some((f64::from(to) + x) as f32)
}

/// Milliseconds, on a 4 ms grid, until a spring from `from` to `to` (started from rest) is at rest. The
/// grid is never early, so a node kept until this time has settled.
pub(crate) fn spring_settle_ms(spring: &Spring, from: f32, to: f32) -> f64 {
    (0..)
        .map(|i| f64::from(i) * 4.)
        .take_while(|&ms| ms < SPRING_CAP_MS)
        .find(|&ms| spring_rest_value(spring, from, to, ms).is_none())
        .unwrap_or(SPRING_CAP_MS)
}

struct Animation {
    from: Value,
    to: Value,
    start: f64,
    transition: Transition,
    /// Initial velocity per lane, in units per second. Zero unless it is a spring.
    velocity: [f32; 4],
}
impl Animation {
    /// Milliseconds since the delay ran out; zero while the delay runs.
    fn after_delay(&self, now: f64) -> f64 {
        (now - self.start - f64::from(self.transition.delay)).max(0.)
    }
    /// Displacement from the target per lane at the start.
    fn displacement(&self) -> [f64; 4] {
        let (from, to) = (self.from.lanes(), self.to.lanes());
        std::array::from_fn(|i| f64::from(from[i]) - f64::from(to[i]))
    }
    /// Displacement and velocity per lane of a spring at `now`, in units and units per second.
    fn spring_lanes(&self, spring: &Spring, now: f64) -> ([f64; 4], [f64; 4]) {
        let t = self.after_delay(now) / 1000.;
        let x0 = self.displacement();
        let v0 = self.velocity.map(f64::from);
        let mut x = [0.; 4];
        let mut v = [0.; 4];
        for i in 0..4 {
            (x[i], v[i]) = spring_state(spring, x0[i], v0[i], t);
        }
        (x, v)
    }
    /// The velocity per lane at `now`, in units per second. Zero for an eased transition.
    fn velocity_at(&self, now: f64) -> [f32; 4] {
        match &self.transition.spring {
            Some(spring) => self.spring_lanes(spring, now).1.map(|v| v as f32),
            None => [0.; 4],
        }
    }
    fn at(&self, now: f64) -> Option<Value> {
        if let Some(spring) = &self.transition.spring {
            let (x, v) = self.spring_lanes(spring, now);
            if self.after_delay(now) >= SPRING_CAP_MS
                || x.iter().zip(&v).all(|(&x, &v)| spring_rests(spring, x, v))
            {
                return None;
            }
            let to = self.to.lanes();
            let lanes = std::array::from_fn(|i| (f64::from(to[i]) + x[i]) as f32);
            return Some(self.to.with_lanes(lanes));
        }
        let elapsed = (now - self.start) as f32 - self.transition.delay;
        if elapsed >= self.transition.duration {
            return None;
        }
        let t = if self.transition.duration > 0. {
            elapsed.max(0.) / self.transition.duration
        } else {
            1.
        };
        Some(self.from.mix(self.to, ease(&self.transition, t)))
    }
}

/// What a node animates: one of its properties, or a value the host keeps for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Channel {
    Property(Property),
    /// Opacity of the scrollbar thumb of a `scroll` node.
    Thumb,
    /// Offset of a `scroll` node while a wheel eases it to its target.
    Scroll,
}
impl From<Property> for Channel {
    fn from(property: Property) -> Self {
        Channel::Property(property)
    }
}

/// Keyframe animations of a node: the list they run, and when that list started.
struct Loop {
    animations: Vec<tree::Animation>,
    start: f64,
}

/// What a node's keyframe animations show now, and whether any of them is still running.
#[derive(Default)]
pub struct Keyed {
    /// Values that override the base values of their properties.
    pub values: Vec<(Property, Value)>,
    pub running: bool,
}

/// What each animated channel shows, per node. Times are milliseconds on any monotonic clock.
#[derive(Default)]
pub struct Motion {
    targets: HashMap<(u16, Channel), Value>,
    running: HashMap<(u16, Channel), Animation>,
    loops: HashMap<u16, Loop>,
    /// Nodes that currently have any entry in `running` or `loops`, enabling O(1) static-node skips.
    active_nodes: HashSet<u16>,
}
impl Motion {
    #[inline]
    fn clear_active_if_idle(&mut self, id: u16) {
        if self.running.is_empty() && self.loops.is_empty() {
            self.active_nodes.clear();
        } else if !self.loops.contains_key(&id) && !self.running.keys().any(|&(n, _)| n == id) {
            self.active_nodes.remove(&id);
        }
    }

    /// Whether `id` currently has any running transition or keyframe loop.
    /// Fast path: single branch when nothing in the app is animating.
    #[inline]
    pub fn has_active(&self, id: u16) -> bool {
        (!self.running.is_empty() || !self.loops.is_empty()) && self.active_nodes.contains(&id)
    }

    /// Seeds a target value without starting an animation, if no target is recorded yet.
    /// Used when `SetPaint` dynamically attaches `transitions` or `starting` to an already-drawn static node.
    pub fn seed(&mut self, id: u16, channel: impl Into<Channel>, value: Value) {
        self.targets.entry((id, channel.into())).or_insert(value);
    }

    /// Sets the value a channel should reach and returns what to show now. With a transition and a
    /// previous target, a change animates from the value currently on screen.
    pub fn show(
        &mut self,
        id: u16,
        channel: impl Into<Channel>,
        target: Value,
        transition: Option<&Transition>,
        now: f64,
    ) -> Value {
        let key = (id, channel.into());
        match self.targets.insert(key, target) {
            Some(previous) if previous != target => match transition {
                Some(transition) => {
                    // A spring keeps the velocity it has on screen; one that was at rest starts with its own.
                    let (from, velocity) = self
                        .running
                        .get(&key)
                        .and_then(|a| Some((a.at(now)?, a.velocity_at(now))))
                        .unwrap_or((previous, rest_velocity(transition, target)));
                    let transition = transition.clone();
                    self.running.insert(
                        key,
                        Animation {
                            from,
                            to: target,
                            start: now,
                            transition,
                            velocity,
                        },
                    );
                    self.active_nodes.insert(id);
                }
                None => {
                    if self.running.remove(&key).is_some() {
                        self.clear_active_if_idle(id);
                    }
                }
            },
            _ => {}
        }
        match self.running.get(&key).map(|a| a.at(now)) {
            Some(Some(value)) => value,
            Some(None) => {
                self.running.remove(&key);
                self.clear_active_if_idle(id);
                target
            }
            None => target,
        }
    }
    /// Starts an animation from `from` regardless of the previous target: entering nodes and layout changes.
    pub fn start(
        &mut self,
        id: u16,
        channel: impl Into<Channel>,
        from: Value,
        target: Value,
        transition: &Transition,
        now: f64,
    ) {
        let key = (id, channel.into());
        self.targets.insert(key, target);
        let transition = transition.clone();
        let velocity = rest_velocity(&transition, target);
        self.running.insert(
            key,
            Animation {
                from,
                to: target,
                start: now,
                transition,
                velocity,
            },
        );
        self.active_nodes.insert(id);
    }
    /// The target last set for a channel.
    pub fn target(&self, id: u16, channel: impl Into<Channel>) -> Option<Value> {
        self.targets.get(&(id, channel.into())).copied()
    }
    /// Eased progress of a running transition at `now` (unclamped, matching `ease()`), or `None` if idle/finished.
    /// For a spring, `1 − x(t) / x0` on the lane that moves most (the largest `|x0|`), signed and unclamped, so a
    /// bounce past the target goes above 1 as an eased curve does.
    pub fn progress(&self, id: u16, channel: impl Into<Channel>, now: f64) -> Option<f32> {
        let anim = self.running.get(&(id, channel.into()))?;
        if let Some(spring) = &anim.transition.spring {
            anim.at(now)?;
            let x0 = anim.displacement();
            let lane = (0..4).max_by(|&a, &b| x0[a].abs().total_cmp(&x0[b].abs()))?;
            if x0[lane] == 0. {
                return Some(1.);
            }
            let (x, _) = anim.spring_lanes(spring, now);
            return Some((1. - x[lane] / x0[lane]) as f32);
        }
        let elapsed = (now - anim.start) as f32 - anim.transition.delay;
        if elapsed >= anim.transition.duration {
            return None;
        }
        let t = if anim.transition.duration > 0. {
            elapsed.max(0.) / anim.transition.duration
        } else {
            1.
        };
        Some(ease(&anim.transition, t))
    }
    /// Forgets a channel's target and animation: its value is set by the host again.
    pub fn release(&mut self, id: u16, channel: impl Into<Channel>) {
        let key = (id, channel.into());
        self.targets.remove(&key);
        if self.running.remove(&key).is_some() {
            self.clear_active_if_idle(id);
        }
    }
    /// Whether any animation is still running at `now`, so the backend keeps drawing frames. An animation
    /// whose node is no longer walked (under a hidden node, say) is over once its time has passed.
    pub fn animating(&self, now: f64) -> bool {
        self.running.values().any(|a| a.at(now).is_some())
    }
    /// Whether any node's `channel` is animating at `now`: the scroll glides, for one.
    pub fn animating_on(&self, channel: Channel, now: f64) -> bool {
        self.running
            .iter()
            .any(|((_, c), a)| *c == channel && a.at(now).is_some())
    }
    /// Runs a node's keyframe animations at `now`. A list that differs from the last one restarts them. With
    /// `reduced` (reduced motion), infinite animations do not run. With `frozen` (a capture), each animation shows
    /// its value `frozen` ms after its own start, and none counts as running.
    pub fn keyframes(
        &mut self,
        id: u16,
        animations: &[tree::Animation],
        reduced: bool,
        frozen: Option<f32>,
        now: f64,
    ) -> Keyed {
        if animations.is_empty() {
            if self.loops.remove(&id).is_some() {
                self.clear_active_if_idle(id);
            }
            return Keyed::default();
        }
        let start = match self.loops.get(&id) {
            Some(known) if known.animations == animations => known.start,
            _ => {
                self.loops.insert(
                    id,
                    Loop {
                        animations: animations.to_vec(),
                        start: now,
                    },
                );
                self.active_nodes.insert(id);
                now
            }
        };
        let mut keyed = Keyed::default();
        for animation in animations {
            if reduced && animation.iterations.is_none() {
                continue;
            }
            if let Some(at) = frozen {
                if let Some(value) = sample(animation, at) {
                    keyed.values.push((animation.property, value));
                }
                continue;
            }
            // Time since the animation's own start, which is after its delay.
            let since = (now - start) as f32 - animation.delay;
            let total = animation
                .iterations
                .map_or(f32::INFINITY, |n| n * animation.duration);
            keyed.running |= since < total;
            if since >= 0.
                && let Some(value) = sample(animation, since)
            {
                keyed.values.push((animation.property, value));
            }
        }
        keyed
    }
    /// Drops everything about removed nodes, so a reused id starts fresh.
    pub fn forget(&mut self, ids: &[u16]) {
        if ids.is_empty() {
            return;
        }
        if !self.targets.is_empty() {
            self.targets.retain(|(id, _), _| !ids.contains(id));
        }
        if !self.running.is_empty() {
            self.running.retain(|(id, _), _| !ids.contains(id));
        }
        if !self.loops.is_empty() {
            self.loops.retain(|id, _| !ids.contains(id));
        }
        if !self.active_nodes.is_empty() {
            for id in ids {
                self.active_nodes.remove(id);
            }
        }
    }
}

/// The velocity a transition starts with from rest: a spring's `velocity`, and zero for an eased one.
fn rest_velocity(transition: &Transition, to: Value) -> [f32; 4] {
    transition
        .spring
        .as_ref()
        .map_or([0.; 4], |spring| to.velocity_lanes(spring.velocity))
}

/// The value of a keyframe animation `since` ms after its own start, or None once its iterations are over.
fn sample(animation: &tree::Animation, since: f32) -> Option<Value> {
    let turns = since / animation.duration;
    if animation.iterations.is_some_and(|n| turns >= n) {
        return None;
    }
    let iteration = turns.floor();
    let mut t = turns - iteration;
    if animation.alternate && iteration % 2. == 1. {
        t = 1. - t;
    }
    let property = animation.property;
    let value = |k: &Keyframe| {
        if property.is_color() {
            Value::color(k.color.unwrap_or(0))
        } else {
            Value::Number(k.value.unwrap_or(0.))
        }
    };
    let frames = &animation.keyframes;
    // The last keyframe at or before `t` starts the segment that `t` is in.
    let Some(i) = frames.iter().rposition(|k| k.offset <= t) else {
        return Some(value(&frames[0]));
    };
    Some(match frames.get(i + 1) {
        None => value(&frames[i]),
        Some(next) => {
            let from = &frames[i];
            let local = (t - from.offset) / (next.offset - from.offset);
            value(from).mix(
                value(next),
                timing(animation.easing, animation.bezier, local),
            )
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transition(easing: Easing, duration: f32) -> Transition {
        Transition {
            property: Property::Opacity,
            duration,
            easing,
            ..Default::default()
        }
    }

    #[test]
    fn curves_match_their_css_definitions() {
        let spring = transition(Easing::Spring, 560.);
        assert_eq!((ease(&spring, 0.), ease(&spring, 1.)), (0., 1.));
        // Sample 11 of 28 is the overshoot peak.
        assert!((ease(&spring, 11. / 28.) - 1.0828).abs() < 1e-4);
        let ease_out = transition(Easing::EaseOut, 420.);
        assert!(
            (ease(&ease_out, 0.5) - 0.684).abs() < 0.01,
            "{}",
            ease(&ease_out, 0.5)
        );
        let mut held = ease_out.clone();
        held.hold = 0.25;
        assert_eq!(ease(&held, 0.05), 0.);
        assert_eq!(ease(&held, 1.), 1.);
    }

    fn keyframe(offset: f32, value: f32) -> Keyframe {
        Keyframe {
            offset,
            value: Some(value),
            color: None,
        }
    }

    #[test]
    fn an_infinite_loop_eases_through_its_keyframes() {
        let pulse = tree::Animation {
            property: Property::Opacity,
            keyframes: vec![keyframe(0., 1.), keyframe(0.5, 0.5), keyframe(1., 1.)],
            duration: 3000.,
            easing: Easing::EaseInOut,
            ..Default::default()
        };
        let mut motion = Motion::default();
        let mut at = |now: f64| {
            motion
                .keyframes(1, std::slice::from_ref(&pulse), false, None, now)
                .values[0]
                .1
                .number()
        };
        let shown = [0., 750., 1500., 3000., 4500.].map(&mut at);
        for (got, want) in shown.iter().zip([1., 0.75, 0.5, 1., 0.5]) {
            assert!((got - want).abs() < 1e-4, "{shown:?}");
        }
        // A changed list restarts the loop at the time of the change.
        let slower = tree::Animation {
            duration: 6000.,
            ..pulse
        };
        let restarted = motion.keyframes(1, &[slower], false, None, 4500.);
        assert_eq!(restarted.values[0].1.number(), 1.);
        assert!(restarted.running);
    }

    #[test]
    fn alternate_plays_every_other_iteration_backwards() {
        let breathe = tree::Animation {
            property: Property::Opacity,
            keyframes: vec![keyframe(0., 0.7), keyframe(1., 1.)],
            duration: 5000.,
            easing: Easing::EaseInOut,
            alternate: true,
            ..Default::default()
        };
        let mut motion = Motion::default();
        let mut at = |now: f64| {
            motion
                .keyframes(1, std::slice::from_ref(&breathe), false, None, now)
                .values[0]
                .1
                .number()
        };
        assert_eq!(at(0.), 0.7);
        assert!((at(5000.) - 1.).abs() < 1e-4);
        assert!((at(7500.) - 0.85).abs() < 1e-4);
        assert!((at(10000.) - 0.7).abs() < 1e-4);
    }

    #[test]
    fn colors_interpolate_straight_rgba_including_alpha() {
        let color = |offset, color| tree::Keyframe {
            offset,
            value: None,
            color: Some(color),
        };
        let pulse = tree::Animation {
            property: Property::Background,
            keyframes: vec![
                color(0., 0x9696a00f),
                color(0.5, 0x9696a01f),
                color(1., 0x9696a00f),
            ],
            duration: 1600.,
            easing: Easing::EaseInOut,
            ..Default::default()
        };
        let mut motion = Motion::default();
        let mut at = |now: f64| {
            motion
                .keyframes(1, std::slice::from_ref(&pulse), false, None, now)
                .values[0]
                .1
                .rgba()
        };
        assert_eq!(at(0.), [150., 150., 160., 15.]);
        // Halfway through the first segment the alpha is halfway between 15 and 31; the RGB never changes.
        assert_eq!(at(400.), [150., 150., 160., 23.]);
        assert_eq!(at(800.), [150., 150., 160., 31.]);
    }

    #[test]
    fn a_change_animates_from_what_is_on_screen() {
        let mut motion = Motion::default();
        let fade = transition(Easing::Linear, 100.);
        let show = |m: &mut Motion, v: f32, now| {
            m.show(1, Property::Opacity, Value::Number(v), Some(&fade), now)
                .number()
        };
        assert_eq!(
            show(&mut motion, 1., 0.),
            1.,
            "the first value shows at once"
        );
        assert_eq!(show(&mut motion, 0., 0.), 1.);
        assert!((show(&mut motion, 0., 50.) - 0.5).abs() < 1e-6);
        // Turning around halfway starts from 0.5, not from 0.
        assert!((show(&mut motion, 1., 50.) - 0.5).abs() < 1e-6);
        assert!((show(&mut motion, 1., 100.) - 0.75).abs() < 1e-6);
        assert_eq!(show(&mut motion, 1., 200.), 1.);
        assert!(!motion.animating(200.));
    }

    fn spring(stiffness: f32, damping: f32) -> Spring {
        Spring {
            stiffness,
            damping,
            mass: 1.,
            velocity: 0.,
            rest_delta: 0.01,
        }
    }

    fn spring_transition(spring: Spring) -> Transition {
        Transition {
            property: Property::Opacity,
            spring: Some(spring),
            ..Default::default()
        }
    }

    #[test]
    fn closed_form_matches_fine_step_integration_in_every_regime() {
        // Reference: classic RK4 at dt = 0.1 ms. Plain Euler at this step drifts past 1e-3 over 0.5 s.
        let (x0, v0) = (1_f64, 0.5_f64);
        // Under-, critically and over-damped (critical is 2·√(k·m)).
        for damping in [20., 2. * 800_f32.sqrt(), 120.] {
            let s = spring(800., damping);
            let (k, c) = (800_f64, f64::from(damping));
            let accel = |x: f64, v: f64| -(c * v + k * x);
            let dt = 1e-4;
            let (mut x, mut v, mut t) = (x0, v0, 0_f64);
            for checkpoint in [0.05, 0.2, 0.5] {
                while t < checkpoint - 1e-12 {
                    let (k1x, k1v) = (v, accel(x, v));
                    let (k2x, k2v) = (
                        v + dt / 2. * k1v,
                        accel(x + dt / 2. * k1x, v + dt / 2. * k1v),
                    );
                    let (k3x, k3v) = (
                        v + dt / 2. * k2v,
                        accel(x + dt / 2. * k2x, v + dt / 2. * k2v),
                    );
                    let (k4x, k4v) = (v + dt * k3v, accel(x + dt * k3x, v + dt * k3v));
                    x += dt / 6. * (k1x + 2. * k2x + 2. * k3x + k4x);
                    v += dt / 6. * (k1v + 2. * k2v + 2. * k3v + k4v);
                    t += dt;
                }
                let (cx, cv) = spring_state(&s, x0, v0, checkpoint);
                assert!(
                    (cx - x).abs() < 1e-3 && (cv - v).abs() < 1e-3,
                    "damping {damping} at {checkpoint} s: closed ({cx}, {cv}) vs ({x}, {v})"
                );
            }
        }
    }

    #[test]
    fn a_retarget_keeps_position_and_velocity() {
        let mut motion = Motion::default();
        let transition = spring_transition(spring(800., 40.));
        let key = (1, Channel::Property(Property::Opacity));
        let show = |m: &mut Motion, to: f32, now| {
            m.show(
                1,
                Property::Opacity,
                Value::Number(to),
                Some(&transition),
                now,
            )
            .number()
        };
        show(&mut motion, 0., 0.);
        show(&mut motion, 1., 0.);
        let before = motion.running[&key].velocity_at(60.)[0];
        let (old_before, old_after) = (
            motion.running[&key].at(59.5).unwrap().number(),
            motion.running[&key].at(60.5).unwrap().number(),
        );
        // Finite difference of the old spring at 60 ms, to check the analytic velocity itself.
        assert!(
            ((old_after - old_before) - before * 0.001).abs() < 1e-4,
            "{before}"
        );
        let on_screen = motion.running[&key].at(60.).unwrap().number();
        let shown = show(&mut motion, 0.2, 60.);
        assert!((shown - on_screen).abs() < 1e-4);
        let after = motion.running[&key].velocity_at(60.)[0];
        assert!((after - before).abs() < 1e-4, "{before} vs {after}");
    }

    #[test]
    fn spring_velocity_applies_only_from_rest() {
        let mut motion = Motion::default();
        let key = (1, Channel::Property(Property::Opacity));
        let kicked = Transition {
            property: Property::Opacity,
            spring: Some(Spring {
                velocity: 5.,
                ..spring(800., 40.)
            }),
            ..Default::default()
        };
        let show = |m: &mut Motion, to: f32, now| {
            m.show(1, Property::Opacity, Value::Number(to), Some(&kicked), now)
        };
        show(&mut motion, 0., 0.);
        show(&mut motion, 1., 0.);
        assert_eq!(motion.running[&key].velocity_at(0.)[0], 5.);
        let moving = motion.running[&key].velocity_at(100.)[0];
        show(&mut motion, 0.5, 100.);
        assert!((motion.running[&key].velocity_at(100.)[0] - moving).abs() < 1e-4);
        // Back at rest after the spring has settled, a new change starts with its own velocity again.
        show(&mut motion, 0., 5000.);
        assert_eq!(motion.running[&key].velocity_at(5000.)[0], 5.);
    }

    #[test]
    fn a_spring_rests_below_rest_delta_and_stops_animating() {
        let mut motion = Motion::default();
        let transition = spring_transition(spring(800., 56.));
        let show = |m: &mut Motion, to: f32, now| {
            m.show(
                1,
                Property::Opacity,
                Value::Number(to),
                Some(&transition),
                now,
            )
            .number()
        };
        show(&mut motion, 0., 0.);
        show(&mut motion, 1., 0.);
        assert!(motion.animating(10.));
        assert!(!motion.animating(3000.));
        assert_eq!(show(&mut motion, 1., 3000.), 1., "rest snaps to the target");
        assert!(motion.running.is_empty());
    }

    #[test]
    fn critical_damping_never_changes_sign() {
        let critical = spring(800., 2. * 800_f32.sqrt());
        for v0 in [0., -20.] {
            let (mut min, mut t) = (f64::MAX, 0.);
            while t < 2. {
                min = min.min(spring_state(&critical, 1., v0, t).0);
                t += 0.001;
            }
            assert!(min > -1e-9, "v0 {v0}: x went to {min}");
        }
    }

    #[test]
    fn an_underdamped_spring_overshoots_past_full_progress() {
        let mut motion = Motion::default();
        let transition = spring_transition(spring(800., 10.));
        let show = |m: &mut Motion, to: f32, now| {
            m.show(
                1,
                Property::Opacity,
                Value::Number(to),
                Some(&transition),
                now,
            )
            .number()
        };
        show(&mut motion, 0., 0.);
        show(&mut motion, 1., 0.);
        assert!(motion.progress(1, Property::Opacity, 0.).unwrap().abs() < 1e-6);
        let peak = (0..2000)
            .map(|ms| {
                motion
                    .progress(1, Property::Opacity, f64::from(ms) * 5.)
                    .unwrap_or(0.)
            })
            .fold(f32::MIN, f32::max);
        assert!(peak > 1., "an underdamped spring overshoots, peak {peak}");
        assert_eq!(motion.progress(1, Property::Opacity, 10_000.), None);
    }

    #[test]
    fn a_spring_waits_out_its_delay_before_moving() {
        let mut motion = Motion::default();
        let transition = Transition {
            delay: 100.,
            ..spring_transition(spring(800., 40.))
        };
        let show = |m: &mut Motion, to: f32, now| {
            m.show(
                1,
                Property::Opacity,
                Value::Number(to),
                Some(&transition),
                now,
            )
            .number()
        };
        show(&mut motion, 0., 0.);
        show(&mut motion, 1., 0.);
        assert_eq!(show(&mut motion, 1., 50.), 0.);
        assert!(show(&mut motion, 1., 150.) > 0.);
    }

    #[test]
    fn color_lanes_stay_in_range_while_overshooting() {
        let mut motion = Motion::default();
        let transition = Transition {
            property: Property::Background,
            spring: Some(spring(800., 10.)),
            ..Default::default()
        };
        let show = |m: &mut Motion, rgba: u32, now| {
            m.show(
                1,
                Property::Background,
                Value::color(rgba),
                Some(&transition),
                now,
            )
            .rgba()
        };
        show(&mut motion, 0x000000ff, 0.);
        show(&mut motion, 0xffffffff, 0.);
        let mut hit_top = false;
        for ms in (0..3000).step_by(5) {
            let rgba = show(&mut motion, 0xffffffff, f64::from(ms));
            assert!(rgba.iter().all(|c| (0. ..=255.).contains(c)), "{rgba:?}");
            assert_eq!(rgba[3], 255., "alpha does not move");
            hit_top |= rgba[0] == 255.;
        }
        assert!(hit_top, "the overshoot reaches the top of the range");
    }

    #[test]
    fn an_exit_spring_settles_on_its_grid_and_snaps_to_its_target() {
        let s = spring(800., 56.);
        let settle = spring_settle_ms(&s, 1., 0.);
        assert!(settle > 0. && settle < SPRING_CAP_MS, "{settle}");
        assert!(spring_rest_value(&s, 1., 0., settle).is_none());
        assert!(spring_rest_value(&s, 1., 0., settle - 4.).is_some());
    }

    #[test]
    fn an_eased_transition_has_no_velocity_and_keeps_its_retarget() {
        let mut motion = Motion::default();
        let fade = transition(Easing::Linear, 100.);
        motion.show(1, Property::Opacity, Value::Number(1.), Some(&fade), 0.);
        motion.show(1, Property::Opacity, Value::Number(0.), Some(&fade), 0.);
        let key = (1, Channel::Property(Property::Opacity));
        assert_eq!(motion.running[&key].velocity_at(50.), [0.; 4]);
    }
}
