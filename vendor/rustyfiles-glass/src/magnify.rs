pub const FADE_MS: u32 = 160;

/// The bell's height over time. `enter` when the pointer comes onto the dock, `leave` when it goes; the height follows as a SPRING
/// without bounce (`spring::Spring::smooth`; `duration_ms` 0: the animations setting is off, it jumps). A change in mid flight goes
/// on from where the height is WITH THE SPEED IT HAS: it slows, turns and comes back, where the fixed ease this was until 2026-11-13
/// (a smoothstep over `duration_ms`) started again from a standstill at every turn. The thin dock's growth is one of these too.
///
/// It is still a pure function of the time: what is kept is the height and the speed at the last change of target and when that was,
/// and the spring's closed form gives the height at any later moment (no stepping, the same on every display).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Presence {
    /// The height and its speed (per ms) when the target was last changed.
    from: f32,
    vel: f32,
    to: f32,
    started_ms: u64,
    duration_ms: u32,
    /// How far the height swings past its target on the way IN (`spring::Spring::new`'s bounce; 0: none, the default). The way out
    /// never swings: below 0 the icons would be smaller than at rest for a moment.
    bounce: f32,
    /// So long after `started_ms` the height is the target's (to [`PRESENCE_EPS`]) and stays: from then on it IS the target.
    settle_ms: u32,
}

/// The spring's own duration for a `duration_ms`: one and a half times it. `duration_ms` is the time the old ease took from end to
/// end (160 ms); a spring of 240 ms is half way after 64 ms (the ease was after 80), nine tenths of the way after 150 (the ease after
/// 130) and comes to rest more softly.
pub const PRESENCE_SPRING: f32 = 1.5;
/// The height counts as arrived when it is this close to its target (of the bell's full height: far less than a pixel).
pub const PRESENCE_EPS: f32 = 0.001;

/// Smoothstep: 0 to 1 for `t` 0 to 1, slow at both ends.
pub fn ease_in_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

impl Presence {
    /// Away. `duration_ms` is [`FADE_MS`], or 0 when animations are off.
    pub fn new(duration_ms: u32) -> Presence {
        Presence { from: 0.0, vel: 0.0, to: 0.0, started_ms: 0, duration_ms, bounce: 0.0, settle_ms: 0 }
    }

    /// The animations setting changed (the same value again changes nothing): a motion under way ends where it was going.
    pub fn set_duration(&mut self, duration_ms: u32) {
        if self.duration_ms != duration_ms {
            self.duration_ms = duration_ms;
            self.settle_ms = 0;
        }
    }

    /// The setting for a livelier motion (`bounce`, as [`Presence::bounce`]) at `now_ms`. A motion under way goes on from where it is
    /// with the speed it has, as the new spring: it never jumps. The same value again changes nothing.
    pub fn set_bounce(&mut self, bounce: f32, now_ms: u64) {
        if self.bounce == bounce {
            return;
        }
        let (x, v) = self.state(now_ms);
        self.bounce = bounce;
        (self.from, self.vel, self.started_ms) = (x, v, now_ms);
        self.settle_ms = if self.duration_ms == 0 { 0 } else { self.spring().settle_ms(x - self.to, v, PRESENCE_EPS).ceil().min(10_000.0) as u32 };
    }

    fn spring(&self) -> super::dock_spring::Spring {
        let bounce = if self.to >= 1.0 { self.bounce } else { 0.0 };
        super::dock_spring::Spring::new(self.duration_ms as f32 * PRESENCE_SPRING, bounce)
    }

    /// The height and its speed (per ms) at `now_ms`.
    fn state(&self, now_ms: u64) -> (f32, f32) {
        let elapsed = now_ms.saturating_sub(self.started_ms);
        if self.duration_ms == 0 || elapsed >= u64::from(self.settle_ms) {
            return (self.to, 0.0);
        }
        let (e, v) = self.spring().at(self.from - self.to, self.vel, elapsed as f32);
        (self.to + e, v)
    }

    /// The height at `now_ms`.
    pub fn value(&self, now_ms: u64) -> f32 {
        self.state(now_ms).0
    }

    fn go(&mut self, to: f32, now_ms: u64) {
        if self.to == to {
            return;
        }
        let (x, v) = self.state(now_ms);
        (self.from, self.vel, self.to, self.started_ms) = (x, v, to, now_ms);
        self.settle_ms = if self.duration_ms == 0 { 0 } else { self.spring().settle_ms(x - to, v, PRESENCE_EPS).ceil().min(10_000.0) as u32 };
    }

    /// The pointer is over the dock. The same call again changes nothing.
    pub fn enter(&mut self, now_ms: u64) {
        self.go(1.0, now_ms);
    }

    /// The pointer left.
    pub fn leave(&mut self, now_ms: u64) {
        self.go(0.0, now_ms);
    }

    /// Whether the pointer is (as far as the dock knows) over the dock.
    pub fn is_in(&self) -> bool {
        self.to == 1.0
    }

    /// True once the height has reached its target: no more frames are needed until the pointer moves or leaves.
    pub fn settled(&self, now_ms: u64) -> bool {
        self.duration_ms == 0 || now_ms.saturating_sub(self.started_ms) >= u64::from(self.settle_ms)
    }

    /// True when the height is 0 and staying there: the dock is at rest and nothing needs to be drawn differently.
    pub fn at_rest(&self, now_ms: u64) -> bool {
        self.to == 0.0 && self.settled(now_ms)
    }
}
