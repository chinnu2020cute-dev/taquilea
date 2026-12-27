//! How far things are drawn.
//!
//! The engine has the distance of its objects' detail in its settings and a second time as a scale of the world's, which it sets to one when its
//! levels of detail start, whatever the settings say. So the setting alone moves the grass and nothing else: the scale is put back in every frame.
//!
//! From Tequila (`crates/larp-hle/src/settings.rs`, `hold_lod_scale`), as larp-more-better v0.8.1 holds it (GPL-3.0-or-later).
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering::*};
use std::sync::{Mutex, OnceLock};

use larp_game::hooks::Hooks;

static AT: AtomicUsize = AtomicUsize::new(0);
/// The scale that is wanted (an `f32`'s bits; nought: the engine's own), the one we put there last, and the engine's own it stands for.
static WANTED: AtomicU32 = AtomicU32::new(0);
/// Player's configured base scale (`f32` bits; 0: engine's own `1.0`), and opt-in `AUTO_DRAW` percentage (`u32::MAX`: unthrottled).
static PLAYER_PICK: AtomicU32 = AtomicU32::new(0);
static AUTO_PERCENT: AtomicU32 = AtomicU32::new(u32::MAX);
static PUT: AtomicU32 = AtomicU32::new(0);
static OWN: AtomicU32 = AtomicU32::new(0);

fn auto_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("LARP_AUTO_DRAW").is_some_and(|v| v == "1")
            || std::env::var_os("PROSECCO_AUTO_DRAW").is_some_and(|v| v == "1")
    })
}

fn update_effective() {
    let pick_bits = PLAYER_PICK.load(Relaxed);
    let auto_pct = AUTO_PERCENT.load(Relaxed);
    if !auto_on() || auto_pct == u32::MAX {
        WANTED.store(pick_bits, Relaxed);
        return;
    }
    let base = if pick_bits == 0 { 1.0f32 } else { f32::from_bits(pick_bits) };
    let limited = base.min(base * (auto_pct as f32 / 100.0));
    WANTED.store(limited.to_bits(), Relaxed);
}

/// The player's distance of the objects' detail; none: the engine's own.
pub(crate) fn set(scale: Option<f64>) {
    let bits = scale.filter(|v| *v > 0.0).map_or(0, |v| (v as f32).to_bits());
    PLAYER_PICK.store(bits, Relaxed);
    update_effective();
}

/// Opt-in frame-rate adaptive draw distance (`LARP_AUTO_DRAW=1` or `PROSECCO_AUTO_DRAW=1`, off by default),
/// ported from Prosecco v6.5 `overlay::autodraw`.
struct Auto {
    percent: u32,
    recent: [f64; 3],
    seen: usize,
    calm: u32,
    wait: u32,
    since_up: u32,
    since_down: u32,
    settle: u32,
    away: u32,
}

impl Auto {
    const FLOOR: u32 = 50;
    const LOW: f64 = 26.0;
    const HIGH: f64 = 33.0;
    const DOWN_STEP: u32 = 10;
    const UP_STEP: u32 = 5;
    const WAIT: u32 = 2;
    const WAIT_MOST: u32 = 16;
    const REGRET: u32 = 4;
    const FORGIVEN: u32 = 24;
    const SETTLE: u32 = 4;

    const fn new() -> Self {
        Self { percent: 100, recent: [0.0; 3], seen: 0, calm: 0, wait: Self::WAIT, since_up: u32::MAX, since_down: 0, settle: Self::SETTLE, away: 0 }
    }

    fn elsewhere(&mut self) {
        self.away = self.away.saturating_add(1);
        if self.away >= 1 {
            (self.settle, self.seen, self.calm) = (Self::SETTLE, 0, 0);
        }
    }

    fn window(&mut self, fps: f64, cap: u32) -> Option<u32> {
        let at = self.percent.clamp(Self::FLOOR, 100);
        self.percent = at;
        self.since_up = self.since_up.saturating_add(1);
        self.since_down = self.since_down.saturating_add(1);
        self.away = 0;
        if self.settle > 0 {
            self.settle -= 1;
            return None;
        }
        if self.since_down >= Self::FORGIVEN {
            self.wait = Self::WAIT;
        }
        self.recent.rotate_left(1);
        self.recent[2] = fps;
        self.seen += 1;
        if self.seen < self.recent.len() {
            return None;
        }
        let mut sorted = self.recent;
        sorted.sort_by(f64::total_cmp);
        let median = sorted[1];
        let (mut low, mut high) = (Self::LOW, Self::HIGH);
        if cap > 0 && f64::from(cap) <= Self::HIGH {
            high = f64::from(cap) - 0.7;
            low = low.min(f64::from(cap) - 2.0);
        }
        if median < low && fps < low {
            self.calm = 0;
            if at == Self::FLOOR {
                return None;
            }
            if self.since_up <= Self::REGRET {
                self.wait = (self.wait * 2).min(Self::WAIT_MOST);
            }
            (self.since_down, self.seen) = (0, 0);
            self.percent = at.saturating_sub(Self::DOWN_STEP).max(Self::FLOOR);
            return Some(self.percent);
        }
        self.calm = if median >= high { self.calm + 1 } else { 0 };
        if self.calm < self.wait || at == 100 {
            return None;
        }
        (self.calm, self.since_up, self.seen) = (0, 0, 0);
        self.percent = (at + Self::UP_STEP).min(100);
        Some(self.percent)
    }
}

static AUTO: Mutex<Auto> = Mutex::new(Auto::new());

/// Called once per 5-second frame-rate report window from `render::frames::shown()`.
pub(crate) fn observe_rate(fps: f64, draws_per_frame: f64, cap: u32) {
    if !auto_on() || !fps.is_finite() {
        return;
    }
    let mut auto = AUTO.lock().unwrap_or_else(|e| e.into_inner());
    if draws_per_frame < 1500.0 {
        auto.elsewhere();
        return;
    }
    if let Some(percent) = auto.window(fps, cap) {
        AUTO_PERCENT.store(if percent >= 100 { u32::MAX } else { percent }, Relaxed);
        update_effective();
        tracing::info!(percent, fps = format_args!("{fps:.1}"), draws = draws_per_frame as u64, "the engine: adaptive draw distance (AUTO_DRAW)");
    }
}

/// With `now` there, ours `put` last, `own` the engine's: what to write, if anything, and the engine's own from here on.
fn step(want: u32, now: u32, put: u32, own: u32) -> (Option<u32>, u32) {
    let own = if now != 0 && now != put { now } else { own };
    if want != 0 {
        ((now != want).then_some(want), own)
    } else {
        ((put != 0 && now == put && own != 0 && own != now).then_some(own), own)
    }
}

pub(super) fn frame() {
    let (at, want, put) = (AT.load(Acquire), WANTED.load(Relaxed), PUT.load(Relaxed));
    if at == 0 || (want == 0 && put == 0) {
        return;
    }
    // SAFETY: the engine's own aligned number, which it reads and writes whole.
    let scale = unsafe { AtomicU32::from_ptr(at as *mut u32) };
    let now = scale.load(Relaxed);
    let (write, own) = step(want, now, put, OWN.load(Relaxed));
    OWN.store(own, Relaxed);
    if let Some(back) = write {
        scale.store(back, Relaxed);
        static SAID: AtomicU32 = AtomicU32::new(0);
        if SAID.fetch_add(1, Relaxed) < 8 {
            tracing::info!("the engine: the scale of its distances is {} where {} stood", f32::from_bits(back), f32::from_bits(now));
        }
    }
    PUT.store(want, Relaxed);
}

pub(super) fn install(base: usize, hooks: &Hooks) -> Result<(), String> {
    AT.store(base + super::known(hooks.lod_scale, "the scale of its distances")?, Release);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ours_stays_and_the_engines_comes_back() {
        let (one, two, half) = (1f32.to_bits(), 2f32.to_bits(), 0.5f32.to_bits());
        // The engine's stands there, ours goes over it, and again when it puts its own back.
        assert_eq!(step(two, one, 0, 0), (Some(two), one));
        assert_eq!(step(two, two, two, one), (None, one));
        assert_eq!(step(two, one, two, one), (Some(two), one));
        // Another one; then none: the engine's own.
        assert_eq!(step(half, two, two, one), (Some(half), one));
        assert_eq!(step(0, half, half, one), (Some(one), one));
        // Not made yet (nought): ours goes there, and nothing is taken for the engine's own.
        assert_eq!(step(two, 0, 0, 0), (Some(two), 0));
        assert_eq!(step(0, two, two, 0), (None, 0));
    }

    #[test]
    fn a_frame_puts_it_there() {
        let scale = Box::leak(Box::new(AtomicU32::new(1f32.to_bits())));
        AT.store(scale.as_ptr() as usize, Release);
        set(Some(1.5));
        frame();
        assert_eq!(f32::from_bits(scale.load(Relaxed)), 1.5);
        set(None);
        frame();
        assert_eq!(f32::from_bits(scale.load(Relaxed)), 1.0);
        AT.store(0, Release);
    }

    #[test]
    fn adaptive_draw_distance_steps_down_below_26_and_recovers_gradually() {
        let mut auto = Auto { settle: 0, ..Auto::new() };
        for _ in 0..10 {
            assert_eq!(auto.window(28.0, 60), None);
        }
        assert_eq!(auto.window(24.0, 60), None);
        assert_eq!(auto.window(24.0, 60), Some(90));
        // Calm recovery above 33 fps after WAIT windows.
        assert_eq!(auto.window(35.0, 60), None);
        assert_eq!(auto.window(35.0, 60), None);
        assert_eq!(auto.window(35.0, 60), None);
        assert_eq!(auto.window(35.0, 60), Some(95));
    }
}
