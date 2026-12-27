//! Dynamic VRAM pressure, tier guard, and frame-time upload pacing.
//!
//! Ported from Prosecco v6.5 (`cardmem::Pressure`, `stream6`, and `vice`, GPL-3.0-or-later):
//! - Distance-band mip thinning (`band_drop`) steps up when dedicated VRAM exceeds the target
//!   margin or the title's streaming pool refuses allocations, thinning distant bands first while
//!   keeping the nearest camera band whole unless the streaming pool itself is starving.
//! - Five usage tiers (`tier`) with cooldown hysteresis scale speculative texture upgrade bandwidth
//!   (`finer_budget`, `list_budget`) and unused kept-mip cache retention (`kept_cap`).
//! - Recent frame-time tracking (`presented`) holds back background texture upgrades and spare
//!   cache growth during slow frames (< 28 FPS) and for 90 frames after pressure subsides.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock, PoisonError};

use super::{card, limit};

const MIB: u64 = 1 << 20;

pub(crate) const MOST_PRESSURE: u32 = 4;
/// Maximum pressure level requested by VRAM usage past target/budget alone on tight cards:
/// keeps the nearest band (band 3) at the player's chosen detail unless the streaming pool refuses.
const CARD_OVER_MOST: u32 = 2;
const RAISE_FRAMES: u32 = 8;
const LOWER_FRAMES: u32 = 150;
const BOUNCE_FRAMES: u32 = 300;
const MOST_BOUNCES: u32 = 3;

/// Enabled by default (`LARP_VRAM_GUARD=0` or `PROSECCO_STREAM6=0` turns it off).
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let explicit = std::env::var("LARP_VRAM_GUARD")
            .ok()
            .or_else(|| std::env::var("PROSECCO_STREAM6").ok());
        explicit.is_none_or(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
    })
}

fn over_budget_floor_for(value: Option<&str>, tight: bool) -> u32 {
    match value.map(str::trim) {
        Some("1" | "on" | "true" | "yes") => MOST_PRESSURE,
        Some("0" | "off" | "false" | "no") => CARD_OVER_MOST,
        _ if tight => CARD_OVER_MOST,
        _ => MOST_PRESSURE,
    }
}

fn over_budget_floor(room: u64) -> u32 {
    static ASKED: OnceLock<Option<String>> = OnceLock::new();
    let value = ASKED.get_or_init(|| std::env::var("LARP_NEAR_THIN_OVER_BUDGET").ok()).as_deref();
    over_budget_floor_for(value, limit::is_tight(room))
}

/// Mip levels dropped for `band` (0 farthest .. 3 nearest) at pressure `level` (0..=4).
pub(crate) fn adaptive_drop_for(level: u32, band: u32) -> u32 {
    const DROPS: [[u32; 4]; MOST_PRESSURE as usize + 1] = [
        [0, 0, 0, 0],
        [1, 1, 0, 0],
        [2, 1, 1, 0],
        [3, 2, 1, 1],
        [3, 2, 2, 2],
    ];
    DROPS[level.min(MOST_PRESSURE) as usize][band.min(3) as usize]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Pressure {
    pub(crate) level: u32,
    hot: u32,
    calm: u32,
    bounces: u32,
    since_lower: u32,
    refused_level: u32,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Sample {
    pub(crate) refused: u64,
    pub(crate) pool_milli: u64,
    pub(crate) card_floor: Option<u32>,
}

impl Default for Pressure {
    fn default() -> Self {
        Self::NEW
    }
}

impl Pressure {
    const NEW: Self = Self {
        level: 0,
        hot: 0,
        calm: 0,
        bounces: 0,
        since_lower: u32::MAX,
        refused_level: 0,
    };

    pub(crate) fn step(&mut self, s: Sample) -> Option<u32> {
        self.since_lower = self.since_lower.saturating_add(1);
        let floor = if s.refused > 0 { MOST_PRESSURE } else { s.card_floor.unwrap_or(0) };
        if self.level < floor {
            self.calm = 0;
            self.hot += 1;
            if self.hot >= RAISE_FRAMES {
                self.hot = 0;
                if self.since_lower <= BOUNCE_FRAMES {
                    self.bounces = (self.bounces + 1).min(MOST_BOUNCES);
                }
                self.level += 1;
                if s.refused > 0 {
                    self.refused_level = self.level;
                }
                return Some(self.level);
            }
            return None;
        }
        self.hot = 0;
        let full_holds = s.pool_milli >= 900
            && match s.card_floor {
                None => true,
                Some(0) => false,
                Some(_) => self.level <= self.refused_level.max(CARD_OVER_MOST),
            };
        if full_holds || self.level == floor {
            self.calm = 0;
            return None;
        }
        self.calm += 1;
        if self.level > 0 && self.calm >= LOWER_FRAMES << self.bounces {
            self.calm = 0;
            self.level -= 1;
            self.refused_level = self.refused_level.min(self.level);
            self.since_lower = 0;
            if self.level == 0 {
                self.bounces = self.bounces.saturating_sub(1);
            }
            return Some(self.level);
        }
        None
    }
}

fn usage_tier(used: u64, budget: u64) -> u32 {
    if budget == 0 {
        return 0;
    }
    match u128::from(used) * 100 / u128::from(budget) {
        0..=74 => 0,
        75..=84 => 1,
        85..=91 => 2,
        92..=95 => 3,
        _ => 4,
    }
}

fn step_tier(old: u32, cool: u32, now: u32) -> (u32, u32) {
    if now >= old {
        (now, if now > 0 { 30 } else { 0 })
    } else if cool > 0 {
        (old, cool - 1)
    } else {
        (old - 1, 10)
    }
}

static LEVEL: AtomicU32 = AtomicU32::new(0);
static TIER: AtomicU32 = AtomicU32::new(0);
static TIER_COOL: AtomicU32 = AtomicU32::new(0);
static LATE_BITS: AtomicU32 = AtomicU32::new(0);
static VICE_COOL: AtomicU32 = AtomicU32::new(0);
static BAND_CALLS: AtomicU64 = AtomicU64::new(0);
static STATE: Mutex<(Pressure, u64)> = Mutex::new((Pressure::NEW, 0));

#[allow(dead_code)]
#[inline]
pub(crate) fn level() -> u32 {
    LEVEL.load(Relaxed)
}

#[allow(dead_code)]
#[inline]
pub(crate) fn tier() -> u32 {
    TIER.load(Relaxed)
}

/// Hot-path lock-free distance-band drop queried by `engine::small::level`.
#[inline]
pub(crate) fn band_drop(band: u32) -> u32 {
    if !enabled() {
        return 0;
    }
    BAND_CALLS.fetch_add(1, Relaxed);
    adaptive_drop_for(LEVEL.load(Relaxed), band)
}

/// Records one presented real frame interval (`us` microseconds).
pub(crate) fn presented(us: u32) {
    if !enabled() {
        return;
    }
    let history = (LATE_BITS.load(Relaxed) << 1 | u32::from(us > 35_714)) & 255;
    LATE_BITS.store(history, Relaxed);
    let cool = if LEVEL.load(Relaxed) > 0 || TIER.load(Relaxed) >= 2 {
        90
    } else {
        VICE_COOL.load(Relaxed).saturating_sub(1)
    };
    VICE_COOL.store(cool, Relaxed);
}

#[inline]
pub(crate) fn late() -> bool {
    enabled() && LATE_BITS.load(Relaxed).count_ones() >= 5
}

/// Scales the per-frame byte budget for speculative texture upgrades (`FINER_A_FRAME`).
pub(crate) fn finer_budget(bound: u64) -> u64 {
    if !enabled() {
        return bound;
    }
    let t = TIER.load(Relaxed).min(4) as usize;
    let tier_cap = [48, 36, 24, 16, 8][t] * MIB;
    let by_pressure = match (LEVEL.load(Relaxed), late()) {
        (0, false) => bound,
        (0, true) | (1, false) => bound * 3 / 4,
        (1 | 2, _) => bound / 2,
        _ => bound / 4,
    };
    bound.min(tier_cap).min(by_pressure).max(4 * MIB)
}

/// Scales the per-command-list byte cap (`AT_ONCE`) on the file texture copy queue.
pub(crate) fn list_budget(bound: u64) -> u64 {
    if !enabled() {
        return bound;
    }
    let t = TIER.load(Relaxed).min(4) as usize;
    bound.min([64, 56, 40, 24, 16][t] * MIB)
}

/// Caps unused kept file textures under VRAM pressure or post-pressure cooldown.
pub(crate) fn kept_cap(most: u64, budget: Option<(u64, u64)>) -> u64 {
    if !enabled() {
        return most;
    }
    let Some((room, used)) = budget.filter(|&(room, _)| room != 0) else {
        return most;
    };
    if !limit::is_tight(room) && LEVEL.load(Relaxed) == 0 && TIER.load(Relaxed) < 2 {
        return most;
    }
    let t = TIER.load(Relaxed);
    let lvl = LEVEL.load(Relaxed);
    if lvl >= 2 || t >= 3 || used >= limit::target_of(room) {
        return most.min(16 * MIB);
    }
    if lvl == 1 || t == 2 || VICE_COOL.load(Relaxed) > 0 {
        return most.min(48 * MIB);
    }
    let target = limit::target_of(room);
    let spare = target.saturating_sub(used).saturating_sub(u64::from(t) * 64 * MIB);
    if limit::is_tight(room) {
        let base = 64 * MIB;
        let adaptive = if spare >= 256 * MIB {
            base + 128 * MIB
        } else if spare >= 128 * MIB {
            base + 64 * MIB
        } else if spare >= 64 * MIB {
            base + 32 * MIB
        } else {
            base
        };
        most.min(adaptive)
    } else {
        most
    }
}

/// Stepped once per rendered frame (`Renderer::frame`).
pub(crate) fn frame() {
    if !enabled() {
        return;
    }
    let memory = card::memory_used().filter(|&[_, room]| room != 0);
    if let Some([used, room]) = memory {
        let (t, c) = step_tier(TIER.load(Relaxed), TIER_COOL.load(Relaxed), usage_tier(used, room));
        TIER.store(t, Relaxed);
        TIER_COOL.store(c, Relaxed);
    } else {
        TIER.store(0, Relaxed);
        TIER_COOL.store(0, Relaxed);
    }

    let card_floor = memory.map(|[used, room]| {
        if used > room {
            over_budget_floor(room)
        } else if used > limit::target_of(room) {
            CARD_OVER_MOST
        } else {
            0
        }
    });

    let [pool_used, pool_budget, refused_total] = crate::system::streamed_pressure_sample().unwrap_or([0; 3]);
    let mut state = STATE.lock().unwrap_or_else(PoisonError::into_inner);
    let refused = refused_total.saturating_sub(state.1);
    state.1 = refused_total;
    let pool_milli = if pool_budget == 0 {
        0
    } else {
        (u128::from(pool_used) * 1000 / u128::from(pool_budget)) as u64
    };
    if let Some(next) = state.0.step(Sample { refused, pool_milli, card_floor }) {
        LEVEL.store(next, Relaxed);
        let [used_mb, room_mb, target_mb] = memory.map_or([0; 3], |[u, r]| [u >> 20, r >> 20, limit::target_of(r) >> 20]);
        tracing::info!(
            level = next,
            tier = TIER.load(Relaxed),
            used_mb,
            target_mb,
            room_mb,
            pool_mb = pool_used >> 20,
            pool_budget_mb = pool_budget >> 20,
            refused,
            "PC renderer: streaming pressure: far streamed textures thinned to level {next} of {MOST_PRESSURE} (0: as the title chooses)"
        );
    }
}

pub(crate) fn line() -> String {
    let [used, room] = card::memory_used().unwrap_or([0, 0]);
    let target = limit::target_of(room);
    format!(
        "vram guard: level {} of {MOST_PRESSURE}, tier {}, late {}, {} of {} MiB (target {} MiB), {} band checks",
        LEVEL.load(Relaxed),
        TIER.load(Relaxed),
        late(),
        used >> 20,
        room >> 20,
        target >> 20,
        BAND_CALLS.load(Relaxed),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRESSED: Sample = Sample { refused: 100, pool_milli: 1000, card_floor: Some(0) };
    const CALM: Sample = Sample { refused: 0, pool_milli: 700, card_floor: Some(0) };
    const OVER_TARGET: Sample = Sample { card_floor: Some(CARD_OVER_MOST), ..CALM };

    fn run(p: &mut Pressure, s: Sample, frames: u32) -> Vec<u32> {
        (0..frames).filter_map(|_| p.step(s)).collect()
    }

    #[test]
    fn far_bands_thin_first_and_nearest_stays_whole_until_level_three() {
        assert_eq!([0, 1, 2, 3].map(|b| adaptive_drop_for(0, b)), [0, 0, 0, 0]);
        assert_eq!([0, 1, 2, 3].map(|b| adaptive_drop_for(1, b)), [1, 1, 0, 0]);
        assert_eq!([0, 1, 2, 3].map(|b| adaptive_drop_for(2, b)), [2, 1, 1, 0]);
        assert_eq!([0, 1, 2, 3].map(|b| adaptive_drop_for(3, b)), [3, 2, 1, 1]);
        assert_eq!([0, 1, 2, 3].map(|b| adaptive_drop_for(4, b)), [3, 2, 2, 2]);
    }

    #[test]
    fn tight_card_over_target_caps_at_level_two_while_refusals_reach_four() {
        let mut p = Pressure::default();
        assert_eq!(run(&mut p, OVER_TARGET, 10_000), [1, 2]);
        assert_eq!(run(&mut p, PRESSED, RAISE_FRAMES * 2), [3, 4]);
        assert_eq!(run(&mut p, OVER_TARGET, LOWER_FRAMES * 4), [3, 2]);
        assert_eq!(run(&mut p, CALM, LOWER_FRAMES * 8), [1, 0]);
    }

    #[test]
    fn usage_tiers_and_gradual_recovery() {
        for (v, expected) in [(74, 0), (75, 1), (84, 1), (85, 2), (91, 2), (92, 3), (95, 3), (96, 4), (120, 4)] {
            assert_eq!(usage_tier(v, 100), expected);
        }
        let mut s = step_tier(0, 0, 4);
        for _ in 0..30 {
            s = step_tier(s.0, s.1, 0);
        }
        assert_eq!(s, (4, 0));
        assert_eq!(step_tier(4, 0, 0), (3, 10));
    }
}
