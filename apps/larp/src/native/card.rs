//! Whether a card of this PC can draw what the native program asks of it, before anything is made for it: the same questions as the program's own
//! (`native/`'s `render/card.rs`), asked in a process of its own (`tequila native-card`), so that the classic start has no device of ours in it and a
//! driver that fails here ends nobody else. From Darner's `native/card.rs` (GPL-3.0-or-later).

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

const CAN: &str = "card: ";
const CANNOT: &str = "no card: ";
const IN_PLACE: &str = "Resizable BAR (is it on in the BIOS?)";
const PATIENCE: Duration = Duration::from_secs(30);
const NVIDIA: u32 = 0x10de;

/// A card shows the processor as much of its memory without Resizable BAR (the native program's `render/cvv.rs` draws the same line).
const LITTLE: u64 = 256 << 20;

/// Windows has memory of the card that the processor writes by itself from this build on (11 24H2).
const ITSELF: u32 = 26100;
/// `D3D12GPUUploadHeapsOnUnsupportedOS` of `d3d12.h`: an older one has it for a program that asks, in its developer mode.
const ON_OLDER: windows::core::GUID = windows::core::GUID::from_u128(0x45dc51f3_767f_4588_b206_0baa2b16fbae);

/// The card the native program would take, with its driver's version. `Err`: there is none, and what each lacks. `cvv`:
/// the player wants NVIDIA's driver asked for the memory the processor writes, where Windows has none. The native program asks it
/// anyway, unless `LARP_CVV` says no, and so does this: a card is not to be refused here that it would take.
pub(super) fn ask(cvv: bool) -> Result<String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut other = Command::new(std::env::current_exe()?);
    other.arg("native-card").env("LARP_CVV", if cvv || !is_off(std::env::var("LARP_CVV").ok().as_deref()) { "1" } else { "0" }).env_remove("LARP_LOG_FILE").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).creation_flags(CREATE_NO_WINDOW);
    let mut other = other.spawn().context("asking the graphics card")?;
    let began = Instant::now();
    let ended = loop {
        if let Some(ended) = other.try_wait()? {
            break ended;
        }
        if began.elapsed() > PATIENCE {
            let _ = other.kill();
            let _ = other.wait();
            bail!("the graphics card did not say what it can do within {} s", PATIENCE.as_secs());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut said = String::new();
    other.stdout.take().context("what the card said")?.read_to_string(&mut said)?;
    read(&said).unwrap_or_else(|| bail!("the graphics card could not be asked ({ended})"))
}

/// What the answer ends with: the kind of card its programs are made for (`larp_pack::Card`, in one word).
const KIND: &str = ", programs for ";

/// The kind of card in what [`ask`] says.
pub(super) fn kind(card: &str) -> &str {
    card.rsplit_once(KIND).map_or("", |c| c.1)
}

/// The kind of a card, as `larp_pack::Card` reads and writes it: its maker, the most lanes of a wave it runs, and what else the translator asks of a
/// card (`larp-gpu`'s `host.rs` tells it the same for the classic renderer).
fn kind_of(said: &DXGI_ADAPTER_DESC1, name: &str, device: &ID3D12Device) -> String {
    let mut waves = D3D12_FEATURE_DATA_D3D12_OPTIONS1::default();
    // SAFETY: a structure of the size the query writes. Where the device does not know it, it stays at nought.
    let known = unsafe { device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS1, (&raw mut waves).cast(), size_of_val(&waves) as u32) }.is_ok();
    let mut small = D3D12_FEATURE_DATA_D3D12_OPTIONS4::default();
    // SAFETY: as above.
    let _ = unsafe { device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS4, (&raw mut small).cast(), size_of_val(&small) as u32) };
    let (nvidia, amd) = (said.VendorId == NVIDIA, said.VendorId == 0x1002);
    let maker = if nvidia { "nvidia" } else if amd { "amd" } else { "other" };
    let mut kind = format!("{maker}-{}", if known { waves.WaveLaneCountMax } else { 32 });
    let also = [
        (small.Native16BitShaderOpsSupported.as_bool(), "+half"),
        (larp_gpu::is_blackwell_adapter(nvidia, name), "+blackwell"),
        (amd && larp_shader::emit::rdna2_device(said.DeviceId), "+rdna2"),
        (said.VendorId == 0x1002 && matches!(said.DeviceId, 0x7550 | 0x7590), "+rx9000"),
        (larp_gpu::on_wine(), "+wine"),
    ];
    also.iter().filter(|(is, _)| *is).for_each(|(_, word)| kind += word);
    kind
}

fn read(said: &str) -> Option<Result<String>> {
    said.lines().find_map(|line| {
        let can = line.strip_prefix(CAN).map(|card| Ok(card.trim().to_owned()));
        can.or_else(|| line.strip_prefix(CANNOT).map(|why| Err(anyhow::anyhow!("{}", why.trim()))))
    })
}

/// The answer, as the line [`ask`] reads.
pub(super) fn look() -> String {
    match find() {
        Ok(card) => format!("{CAN}{card}"),
        Err(why) => format!("{CANNOT}{why}"),
    }
}

#[derive(Clone, Copy, Default)]
struct Can {
    model: i32,
    binding: i32,
    tiles: i32,
    mesh: i32,
    rays: i32,
    barriers: bool,
    in_place: bool,
}

impl Can {
    /// (`otherwise`: whether there is memory the processor writes in place where Windows has none.)
    fn of(device: &ID3D12Device, otherwise: impl FnOnce() -> bool) -> Can {
        /// Noughts where the device does not know the group.
        ///
        /// # Safety
        /// `T` is the structure for `group`.
        unsafe fn asked<T: Default>(device: &ID3D12Device, group: D3D12_FEATURE, mut said: T) -> T {
            // SAFETY: the caller's: a structure of the size the query writes.
            let known = unsafe { device.CheckFeatureSupport(group, (&raw mut said).cast(), size_of::<T>() as u32) }.is_ok();
            if known { said } else { T::default() }
        }
        // SAFETY: plain queries, each with the structure it is for.
        unsafe {
            let model = D3D12_FEATURE_DATA_SHADER_MODEL { HighestShaderModel: D3D_SHADER_MODEL_6_6 };
            let plain = asked(device, D3D12_FEATURE_D3D12_OPTIONS, D3D12_FEATURE_DATA_D3D12_OPTIONS::default());
            Can {
                model: asked(device, D3D12_FEATURE_SHADER_MODEL, model).HighestShaderModel.0,
                binding: plain.ResourceBindingTier.0,
                tiles: plain.TiledResourcesTier.0,
                mesh: asked(device, D3D12_FEATURE_D3D12_OPTIONS7, D3D12_FEATURE_DATA_D3D12_OPTIONS7::default()).MeshShaderTier.0,
                rays: asked(device, D3D12_FEATURE_D3D12_OPTIONS5, D3D12_FEATURE_DATA_D3D12_OPTIONS5::default()).RaytracingTier.0,
                barriers: asked(device, D3D12_FEATURE_D3D12_OPTIONS12, D3D12_FEATURE_DATA_D3D12_OPTIONS12::default()).EnhancedBarriersSupported.as_bool(),
                in_place: asked(device, D3D12_FEATURE_D3D12_OPTIONS16, D3D12_FEATURE_DATA_D3D12_OPTIONS16::default()).GPUUploadHeapSupported.as_bool()
                    || otherwise(),
            }
        }
    }

    fn lacks(self) -> Vec<&'static str> {
        [
            (self.model >= D3D_SHADER_MODEL_6_6.0, "shader model 6.6"),
            (self.binding >= D3D12_RESOURCE_BINDING_TIER_3.0, "resource binding tier 3"),
            (self.tiles >= D3D12_TILED_RESOURCES_TIER_2.0, "tiled resources tier 2"),
            (self.mesh >= D3D12_MESH_SHADER_TIER_1.0, "mesh shaders"),
            (self.rays >= D3D12_RAYTRACING_TIER_1_1.0, "ray tracing 1.1"),
            (self.barriers, "enhanced barriers"),
            (self.in_place, IN_PLACE),
        ]
        .into_iter()
        .filter_map(|(can, what)| (!can).then_some(what))
        .collect()
    }
}

/// Windows' build; nought: not known.
fn windows_build() -> u32 {
    use windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW;
    let mut said = OSVERSIONINFOW { dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32, ..Default::default() };
    // SAFETY: a structure of the size it says.
    if unsafe { windows_sys::Wdk::System::SystemServices::RtlGetVersion(&mut said) } == 0 { said.dwBuildNumber } else { 0 }
}

fn asks_windows(build: u32, wine: bool, switch: Option<&str>) -> bool {
    !wine && !is_off(switch) && (1..ITSELF).contains(&build)
}

/// Asks an older Windows for memory of the card that the processor writes, as the native program does before its first device. `false`: it was
/// asked and refused, for its developer mode is off.
fn ask_windows() -> bool {
    let asks = asks_windows(windows_build(), larp_gpu::on_wine(), std::env::var("LARP_UPLOAD_HEAPS_OPT_IN").ok().as_deref());
    // SAFETY: one feature that takes no configuration; this process has made no device yet.
    !asks || unsafe { D3D12EnableExperimentalFeatures(1, &ON_OLDER, None, None) }.is_ok()
}

/// What else could be tried for a card that lacks only what Resizable BAR / NVIDIA's driver provides.
/// (`driver`: what NVIDIA's said when it was asked. `windows`: not refused by an older Windows.)
fn advice(lacks: &[&str], vendor: u32, driver: Option<&Result<u64, String>>, windows: bool) -> String {
    if lacks != [IN_PLACE] {
        return String::new();
    }
    if !windows {
        return "; Windows before 11 24H2 needs Developer Mode for it: turn that on in Windows' Settings (For developers), and Resizable BAR in the BIOS if it is off \
                (LARP_PC_RENDER_SHARED=1 tries it without either, an experiment)"
            .into();
    }
    let why = match driver {
        Some(Ok(shows)) => format!("NVIDIA's driver shows the processor {} MiB of its memory, so it is off: ", shows >> 20),
        Some(Err(why)) => format!("NVIDIA's driver does not offer it either ({why}): "),
        None if vendor == NVIDIA => "NVIDIA's driver was not asked (LARP_CVV=0): ".into(),
        None => String::new(),
    };
    let on = if matches!(driver, Some(Err(_))) { ", or if it is on, update Windows (11 24H2 or later) and the driver" } else { "" };
    format!("; {why}enable Resizable BAR in BIOS{on} (LARP_PC_RENDER_SHARED=1 tries it without, an experiment)")
}

fn is_off(said: Option<&str>) -> bool {
    said.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
}

/// What NVIDIA's driver showed is more than any card shows without Resizable BAR.
fn enough(driver: &Result<u64, String>) -> bool {
    driver.as_ref().is_ok_and(|&shows| shows > LITTLE)
}

fn shared_fallback_allowed(env_val: Option<&str>) -> bool {
    env_val.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes" | "bus"))
}

/// The first card that can do all of it, in the order the native program looks at them.
fn find() -> Result<String, String> {
    let mut refused = Vec::new();
    let windows = ask_windows();
    let shared_ok = shared_fallback_allowed(std::env::var("LARP_PC_RENDER_SHARED").ok().as_deref());
    // SAFETY: plain creations and queries.
    unsafe {
        let factory: IDXGIFactory6 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).map_err(|e| format!("Windows lists no graphics cards: {e}"))?;
        let all = (0..).map_while(|i| factory.EnumAdapterByGpuPreference::<IDXGIAdapter1>(i, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE).ok());
        for card in all {
            let Ok(said) = card.GetDesc1() else { continue };
            if said.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                continue;
            }
            let name = String::from_utf16_lossy(&said.Description).trim_end_matches('\0').trim().to_owned();
            let mut device: Option<ID3D12Device> = None;
            let made = D3D12CreateDevice(&card, D3D_FEATURE_LEVEL_12_0, &mut device);
            let Some(device) = made.ok().and(device) else {
                refused.push(format!("{name} makes no Direct3D 12 device"));
                continue;
            };
            // (Asked as the native program asks, and not taken for granted: it would only refuse the card itself, after its shaders were made.)
            let asks = said.VendorId == NVIDIA && std::env::var("LARP_CVV").is_ok_and(|v| v == "1");
            let mut driver = None;
            let lacks = Can::of(&device, || {
                shared_ok || asks && enough(driver.insert(larp_gpu::driver_shows(&device)))
            })
            .lacks();
            if lacks.is_empty() {
                let driver = card.CheckInterfaceSupport(&IDXGIDevice::IID).unwrap_or(0) as u64;
                let version: Vec<_> = (0..4).rev().map(|i| (driver >> (16 * i) & 0xffff).to_string()).collect();
                return Ok(format!("{name}, driver {}{KIND}{}", version.join("."), kind_of(&said, &name, &device)));
            }
            refused.push(format!("{name} lacks {}{}", lacks.join(", "), advice(&lacks, said.VendorId, driver.as_ref(), windows)));
        }
    }
    Err(if refused.is_empty() { "this PC has no graphics card".into() } else { refused.join("; ") })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_card_is_told_all_it_lacks() {
        assert_eq!(Can::default().lacks().len(), 7);
        let enough = Can { model: 0x66, binding: 3, tiles: 2, mesh: 10, rays: 11, barriers: true, in_place: true };
        assert!(enough.lacks().is_empty());
        assert_eq!(Can { rays: 10, ..enough }.lacks(), ["ray tracing 1.1"]);
        assert_eq!(Can { model: 0x65, in_place: false, ..enough }.lacks().len(), 2);
    }

    #[test]
    fn shared_fallback_is_opt_in() {
        for off in [None, Some(""), Some("0"), Some("off"), Some("OFF"), Some("false"), Some("no"), Some(" 0 ")] {
            assert!(!shared_fallback_allowed(off), "expected off for {off:?}");
        }
        for on in ["1", "on", "ON", "true", "yes", " 1 ", " True ", "bus"] {
            assert!(shared_fallback_allowed(Some(on)), "expected on for {on:?}");
        }
    }

    #[test]
    fn a_card_that_lacks_nothing_else_is_told_what_its_driver_said() {
        let of = |vendor, driver: Option<Result<u64, String>>| advice(&[IN_PLACE], vendor, driver.as_ref(), true);
        let little = of(NVIDIA, Some(Ok(256 << 20)));
        assert!(little.contains("256 MiB") && little.contains("it is off") && !little.contains("24H2"), "{little}");
        let refused = of(NVIDIA, Some(Err("NvAPI_D3D12_QueryCpuVisibleVidmem: -104".into())));
        assert!(refused.contains("-104") && refused.contains("24H2") && !refused.contains("it is off"), "{refused}");
        assert!(of(NVIDIA, None).contains("LARP_CVV=0"));
        let amd = of(0x1002, None);
        assert!(!amd.contains("NVIDIA") && !amd.contains("LARP_CVV"), "{amd}");
        for all in [&little, &refused, &amd] {
            assert!(all.contains("enable Resizable BAR in BIOS") && all.contains("LARP_PC_RENDER_SHARED=1"), "{all}");
        }
        assert_eq!([advice(&["mesh shaders", IN_PLACE], NVIDIA, None, true), advice(&["mesh shaders"], NVIDIA, None, false)], [""; 2]);
    }

    #[test]
    fn a_windows_without_such_memory_is_asked_for_it_and_its_refusal_is_told() {
        assert!([19045, 22631, ITSELF - 1].iter().all(|&build| asks_windows(build, false, None)));
        assert!([0, ITSELF, 26300].iter().all(|&build| !asks_windows(build, false, None)));
        assert!(!asks_windows(19045, true, None) && !asks_windows(19045, false, Some("off")));
        assert!(windows_build() > 10_000);
        let said = advice(&[IN_PLACE], NVIDIA, Some(&Err("-104".into())), false);
        assert!(said.contains("Developer Mode") && said.contains("LARP_PC_RENDER_SHARED=1") && !said.contains("driver"), "{said}");
    }

    #[test]
    fn the_driver_is_asked_unless_the_player_says_no_and_has_to_show_more_than_without_resizable_bar() {
        assert!([None, Some(""), Some("1"), Some("on")].iter().all(|&v| !is_off(v)));
        assert!([Some("0"), Some("off"), Some(" OFF "), Some("false"), Some("no")].iter().all(|&v| is_off(v)));
        assert_eq!([Ok(0), Ok(256 << 20), Ok((256 << 20) + 1), Ok(8 << 30), Err(String::new())].map(|d| enough(&d)), [false, false, true, true, false]);
    }

    #[test]
    fn the_answer_comes_through_among_other_lines() {
        assert_eq!(read("D3D12 runtime: x\ncard: Card 1, driver 32.0\r\n").unwrap().unwrap(), "Card 1, driver 32.0");
        assert_eq!(read("no card: Card 1 lacks mesh shaders\n").unwrap().unwrap_err().to_string(), "Card 1 lacks mesh shaders");
        assert!(read("").is_none());
        assert_eq!((kind("Card 1, driver 32.0, programs for amd-64"), kind("Card 1")), ("amd-64", ""));
        // (Whatever this PC has: an answer, not a crash.)
        assert!(read(&look()).is_some());
        #[cfg(feature = "native-pack")]
        for kind in ["nvidia-32+half", "amd-64+half+rdna2", "other-16"] {
            assert_eq!(kind.parse::<larp_pack::Card>().unwrap().to_string(), kind);
        }
    }
}
