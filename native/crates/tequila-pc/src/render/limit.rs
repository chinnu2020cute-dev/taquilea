//! How much of the card's memory the game may take, and what goes beside it when that is not enough (`docs/PC_RENDER.md`, "A limit for the card's
//! memory").
//!
//! Windows says what it gives us of the card. The player may want the game to stay under less ([`set_most`]). And with [`set_beside`] the textures of the
//! files go into ordinary memory where the card would come nearer than a tenth to that: the card reads them there over the bus, which is slow, but
//! what it draws into and its structures for rays keep their places. (Without it Windows chooses what goes, and brings it back late.)
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::{D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_CUSTOM, D3D12_MEMORY_POOL_L0};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

/// Bytes the player lets the game have (0: what Windows gives).
static MOST: AtomicU64 = AtomicU64::new(0);
/// Dedicated physical bytes of the chosen card (0: not known yet).
static DEDICATED: AtomicU64 = AtomicU64::new(0);
static BESIDE: AtomicBool = AtomicBool::new(false);
/// Cards below 10 GiB use tight-budget margins and 85% physical VRAM cap (Prosecco v6.5 `CITY_BUDGET47`).
pub(crate) const SHARE_UNDER: u64 = 10 << 30;
const ADAPTIVE_PERCENT: u64 = 85;
const MARGIN_LEAST: u64 = 160 << 20;
const MARGIN_TIGHT: u64 = 384 << 20;
/// So much stays free under the limit at the least.
const FREE: u64 = 512 << 20;
/// So much of the PC's memory, and of what Windows can promise of it, is left to others.
const OTHERS: u64 = 2 << 30;

fn adaptive_budget_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let v = std::env::var("LARP_ADAPTIVE_BUDGET")
            .ok()
            .or_else(|| std::env::var("PROSECCO_ADAPTIVE_47").ok());
        v.is_none_or(|s| !matches!(s.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
    })
}

/// Records the physical dedicated VRAM of the selected card.
pub(crate) fn set_dedicated(bytes: u64) {
    DEDICATED.store(bytes, Relaxed);
    if bytes != 0 && adaptive_budget_on() && bytes < SHARE_UNDER {
        let cap_mb = ((u128::from(bytes) * u128::from(ADAPTIVE_PERCENT) / 100) as u64) >> 20;
        tracing::info!(
            dedicated_mb = bytes >> 20,
            cap_mb,
            "PC renderer: tight-VRAM physical cap active ({ADAPTIVE_PERCENT}% of dedicated memory)"
        );
    }
}

pub(crate) fn is_tight(room: u64) -> bool {
    let dedicated = DEDICATED.load(Relaxed);
    if dedicated != 0 {
        dedicated < SHARE_UNDER
    } else {
        room != 0 && room < SHARE_UNDER
    }
}

pub(crate) fn effective_for(bytes: u64, most: u64, dedicated: u64, adaptive: bool) -> u64 {
    let capped = if most == 0 { bytes } else { bytes.min(most) };
    if adaptive && dedicated != 0 && dedicated < SHARE_UNDER && most == 0 {
        capped.min((u128::from(dedicated) * u128::from(ADAPTIVE_PERCENT) / 100) as u64)
    } else {
        capped
    }
}

/// The target VRAM usage below `room`, leaving a wider safety margin on tight (< 10 GiB) cards.
pub(crate) fn target_of(room: u64) -> u64 {
    let margin = if room < SHARE_UNDER {
        (room / 12).max(MARGIN_TIGHT)
    } else {
        (room / 32).max(MARGIN_LEAST)
    };
    room.saturating_sub(margin)
}

/// The game is to stay under so many MiB of the card's memory; none: under what Windows gives it. Counts at once.
pub(crate) fn set_most(mib: Option<u64>) {
    let bytes = mib.unwrap_or(0) << 20;
    if MOST.swap(bytes, Relaxed) != bytes {
        tracing::info!("PC renderer: the card's memory: {}", mib.map_or("as much as Windows gives".into(), |mib| format!("{mib} MiB at the most")));
    }
}

/// Textures of the files go into ordinary memory when the card's comes near its limit. Counts at once.
pub(crate) fn set_beside(on: bool) {
    if BESIDE.swap(on, Relaxed) != on {
        tracing::info!("PC renderer: textures go beside the card when its memory comes near the limit: {}", if on { "yes" } else { "no" });
    }
}

pub(crate) fn beside() -> bool {
    BESIDE.load(Relaxed)
}

/// Of so many bytes that there are, those the game may have.
pub(crate) fn of(bytes: u64) -> u64 {
    effective_for(bytes, MOST.load(Relaxed), DEDICATED.load(Relaxed), adaptive_budget_on())
}

/// What is left until textures go beside the card (below nought: what is over), with `used` bytes of a limit of `room`.
pub(super) fn left([used, room]: [u64; 2]) -> i64 {
    spill_at(room) as i64 - used as i64
}

fn spill_at(room: u64) -> u64 {
    room.saturating_sub((room / 10).max(FREE))
}

/// Show a separate target only when a cap or the texture placement policy sets one.
pub(super) fn target(budget: u64, room: u64, spill: bool) -> Option<u64> {
    if spill { Some(spill_at(room)) } else { (room < budget).then_some(room) }
}

/// Memory of the PC's own that only the card uses.
pub(super) fn ordinary() -> D3D12_HEAP_PROPERTIES {
    D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_CUSTOM,
        CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE,
        MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
        ..Default::default()
    }
}

/// How much of the PC's memory is left, and of what Windows can promise of it: the less of both.
pub(crate) fn ordinary_left() -> Option<u64> {
    // SAFETY: a plain question with a structure that says how large it is.
    let said = unsafe {
        let mut all: MEMORYSTATUSEX = std::mem::zeroed();
        all.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        (GlobalMemoryStatusEx(&mut all) != 0).then_some(all)
    };
    said.map(|all| all.ullAvailPhys.min(all.ullAvailPageFile))
}

/// Whether the PC has so many bytes of its memory for the card, with enough left for everybody else.
pub(super) fn ordinary_has(bytes: u64) -> bool {
    ordinary_left().is_some_and(|left| left >= bytes + OTHERS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_panel_distinguishes_the_cap_and_spill_point_from_the_budget() {
        const GB: u64 = 1 << 30;
        assert_eq!(target(12 * GB, 12 * GB, false), None);
        assert_eq!(target(12 * GB, 10 * GB, false), Some(10 * GB));
        assert_eq!(target(12 * GB, 10 * GB, true), Some(9 * GB));
        assert_eq!(target(4 * GB, 4 * GB, true), Some(4 * GB - FREE));
    }

    #[test]
    fn a_tenth_stays_free_and_half_a_gigabyte_at_the_least() {
        const GIB: u64 = 1 << 30;
        assert_eq!(left([4 * GIB, 10 * GIB]), 5 * GIB as i64);
        assert_eq!(left([4 * GIB, 4 * GIB]), -(FREE as i64));
        assert_eq!(left([GIB, 0]), -(GIB as i64));
    }

    #[test]
    fn tight_cards_cap_effective_budget_at_85_percent_and_keep_wider_target_margin() {
        const MIB: u64 = 1 << 20;
        let six_gb = 5920 * MIB;
        let dxgi = 5152 * MIB;
        let capped = effective_for(dxgi, 0, six_gb, true);
        assert_eq!(capped, six_gb * 85 / 100);
        assert_eq!(effective_for(dxgi, 4800 * MIB, six_gb, true), 4800 * MIB);
        assert_eq!(effective_for(14_800 * MIB, 0, 16_384 * MIB, true), 14_800 * MIB);
        assert_eq!(target_of(5032 * MIB), 5032 * MIB - (5032 * MIB / 12).max(MARGIN_TIGHT));
        assert_eq!(target_of(16_384 * MIB), 16_384 * MIB - (16_384 * MIB / 32));
    }
}
