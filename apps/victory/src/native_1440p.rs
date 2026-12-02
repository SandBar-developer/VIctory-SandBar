//! A 2560x1440 SDR display for the supported Series X retail image (the game,
//! 1.0.2.1): the title presents at 3840x2160 on Series X, its scene drawn at
//! 2560x1440 and scaled up by its own temporal pass. With 1440p asked for
//! (`VICTORY_NATIVE_1440P=1`, or `VICTORY_RENDER_1080P=1` for a 1920x1080
//! scene scaled to 1440p), the title's own settings get what Series S's
//! preset gives them, with a 2560x1440 output, and the UI memory pool and the
//! temporal scene scale are patched before the image is mapped. The SDR
//! display mode stays at stock 3840x2160, as Series S keeps it. The title then
//! makes a 1440p output, lays its UI and pause map out on the 3840x2160 size
//! they are authored for, scales them onto the 2560x1440 targets, and runs no
//! 4K pass.
//!
//! Series S's preset sets three video settings: the legacy UI flag (1), the
//! legacy UI size (3840x2160) and the output size (1920x1080). Every reader
//! (the UI layout, the title's screen size `0x92D7924`, the pause map's
//! target size) takes what it needs from them. Series X's preset has the flag
//! at 0 and no legacy size, so with a 1440p output its menus and HUD were laid
//! out on a 2560x1440 stage with their 4K-sized content, 1.5 times too large.
//!
//! At an output other than the stock 2560x1440 the wide case is handled by
//! [`wide`]: the image's SDR mode is patched to the output's size (the title's
//! screen size and pause map follow the mode it is told, and a 4K mode with a
//! 3440x1440 output left the picture 2560 columns wide: the seam at 74.4%,
//! 2560/3440, and the ghosted half-head of issues 4015 4044 4058), the legacy
//! UI stage is widened while keeping its authored 2160 lines, and the pool is
//! sized for both. Verified at 3440x1440 on an RTX 5070 Ti, Series X, DLSS
//! Performance, frame generation 2x: the pause screen, its map and the world
//! fill the screen with no edge at column 2560. 32:9, HDR, DLSS off and DLAA
//! are not verified; see the pull request.
//!
//! Ported from DexNom's fork (DexNom/VIctory, `apps/victory/src/native_1440p.rs`,
//! GPL-3.0-or-later), its native 1440p part only. Every field is checked
//! against the stock bytes first: another build is refused, not patched.

use anyhow::{Context, Result, ensure};
use victory_formats::texture::{Dimension, Swizzle, Texture, TextureDesc};
use victory_hle::streamline::Mode;
use victory_loader::PreparedImage;

/// Whether `bytes` are the stock ones whose BLAKE3 hash (hex) is `hash`.
/// The stock bytes of each place patched are kept as their hash only: no
/// bytes of the title are in this repository.
pub(super) fn same(bytes: &[u8], hash: &str) -> bool {
    blake3::hash(bytes).to_hex().as_str() == hash
}

pub(super) const RETAIL_BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
const ALLOW_MODDED_ENV: &str = "VICTORY_ALLOW_MODDED";

fn allow_modded() -> bool {
    std::env::var(ALLOW_MODDED_ENV).as_deref() == Ok("1")
}

/// The output size. `VICTORY_NATIVE_SIZE=WxH` asks for one (1280..=7680 by
/// 720..=4320, multiples of 8). Otherwise it follows the shape of the main
/// monitor: 2560x1440 on a 16:9 one (as before), and on a wider one with
/// at least 1440 lines 1440 lines with the width of that shape, so the title
/// draws a picture of the monitor's shape and nothing is stretched or boxed:
/// 3440x1440 on 21:9, 5120x1440 on 32:9. Any other monitor (fewer lines,
/// or taller than 16:9) gets 2560x1440 (see [`for_monitor`]).
pub(super) fn size() -> (u32, u32) {
    static SIZE: std::sync::OnceLock<(u32, u32)> = std::sync::OnceLock::new();
    if STOCK.load(std::sync::atomic::Ordering::Relaxed) {
        return DEFAULT;
    }
    *SIZE.get_or_init(|| {
        let asked = std::env::var("VICTORY_NATIVE_SIZE").ok().and_then(|v| {
            let (w, h) = v.trim().split_once(['x', 'X'])?;
            Some((w.trim().parse::<u32>().ok()?, h.trim().parse::<u32>().ok()?))
        });
        match asked {
            Some(size) if usable(size) => {
                if (size.0, size.1) != DEFAULT && !usable_here(size) {
                    eprintln!("display        {size:?} cannot be shown 1:1 by this monitor; using 2560x1440");
                    return DEFAULT;
                }
                size
            }
            // The monitor's shape only with VICTORY_NATIVE_WIDE=1. The seam
            // the unpatched tree has (a 3440x1440 output with a 2560-wide
            // window: 74.4%, issues 4015 4044 4058) is fixed by [`wide`] when
            // the monitor can show the size; the switch stays opt-in because
            // only 3440x1440 among these shapes was run.
            _ if std::env::var("VICTORY_NATIVE_WIDE").as_deref() == Ok("1") => {
                monitor_size().map_or(DEFAULT, for_monitor)
            }
            _ => DEFAULT,
        }
    })
}

/// The output size before this was settable, and still the one for 16:9.
const DEFAULT: (u32, u32) = (2560, 1440);

fn usable((w, h): (u32, u32)) -> bool {
    (1280..=7680).contains(&w) && (720..=4320).contains(&h) && w % 8 == 0 && h % 8 == 0
}

/// Whether the main monitor can present `size` 1:1. The UI targets follow the
/// presented window, which `lifecycle::fit` shrinks to the screen, so a size
/// the screen must shrink cannot take the wide path: the pool would leave more
/// than the 0x1FFFFF the title's UI setup allows and stop at `0x247AF2D`.
fn usable_here((w, h): (u32, u32)) -> bool {
    let (mw, mh) = physical_monitor_size().or_else(monitor_size).unwrap_or((0, 0));
    mw >= w && mh >= h
}

/// The main monitor's mode in physical pixels. `EnumDisplaySettings` is not
/// virtualised by the desktop's DPI scaling, which `GetSystemMetrics` is
/// before the process is DPI aware (a 3440x1440 desktop at 125% reads
/// 2752x1152 and would silently fall back to 2560x1440).
#[cfg(windows)]
fn physical_monitor_size() -> Option<(u32, u32)> {
    use windows_sys::Win32::Graphics::Gdi::{ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, DEVMODEW};
    // SAFETY: a plain struct of zeros, its size set, filled by the system.
    let mut mode: DEVMODEW = unsafe { std::mem::zeroed() };
    mode.dmSize = u16::try_from(std::mem::size_of::<DEVMODEW>()).ok()?;
    // SAFETY: a valid DEVMODEW of the size given; the null name asks for the
    // display the desktop is on.
    let shown = unsafe { EnumDisplaySettingsW(std::ptr::null(), ENUM_CURRENT_SETTINGS, &mut mode) };
    (shown != 0).then_some((mode.dmPelsWidth, mode.dmPelsHeight))
}

/// Not Windows: nothing to ask.
#[cfg(not(windows))]
fn physical_monitor_size() -> Option<(u32, u32)> {
    None
}

/// The output size for a monitor of `w` by `h` pixels (see [`size`]).
fn for_monitor((w, h): (u32, u32)) -> (u32, u32) {
    if w == 0 || h == 0 {
        return DEFAULT;
    }
    // 16:9 within 1%: as before.
    if (u64::from(w) * 9).abs_diff(u64::from(h) * 16) * 100 <= u64::from(h) * 16 {
        return DEFAULT;
    }
    // Only a wider monitor with room for 1440 lines keeps its shape. Below
    // 1440 lines (1920x1200, 2560x1080, 3840x1080, or a scaled ultrawide:
    // 5120x1440 at 125% reads 4096x1152) and on taller shapes (2560x1600),
    // the title makes smaller UI targets than the 2560x1440 ones the UI pool
    // is sized for, leaves more than 0x1FFFFF of it over and stops at its
    // assert (`int3` at `0x247AF2D`, every start). 2560x1440 starts there.
    if h < DEFAULT.1 || u64::from(w) * 9 < u64::from(h) * 16 {
        return DEFAULT;
    }
    let height = h.min(DEFAULT.1) / 8 * 8;
    let width = (u64::from(height) * u64::from(w) / u64::from(h)) as u32 / 8 * 8;
    let size = (width.min(7680), height);
    if usable(size) { size } else { DEFAULT }
}

/// The main monitor's size in pixels.
#[cfg(windows)]
fn monitor_size() -> Option<(u32, u32)> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
    // SAFETY: plain queries. (The process is not DPI aware yet, so a scaled
    // desktop reports its scaled size; the shape is what counts here.)
    let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    Some((u32::try_from(w).ok()?, u32::try_from(h).ok()?))
}

#[cfg(not(windows))]
fn monitor_size() -> Option<(u32, u32)> {
    None
}

pub(super) fn width() -> u32 {
    size().0
}
pub(super) fn height() -> u32 {
    size().1
}
const SDR_MODE: u32 = 0x0615_c100;
const STOCK_SDR_MODE: &str = "abfb5438d8153b6a0b8d08f33f4f0066e5383925b55aacc5f669131f3f51d4cf";
const LEGACY_UI_WIDTH: u32 = 3840;
const LEGACY_UI_HEIGHT: u32 = 2160;
/// The UI memory pool's size in the UI setup at `0x247AD10`: `mov ecx,
/// 0x4000000`, the Series X value (Series S: `0x5200000`, picked by
/// `cmovne` on the title's Series S check).
const UI_POOL: u32 = 0x0247_ad4a;
const TEMPORAL_SCALE: u32 = 0x028f_1e7e;
/// The settings collection's copy (`0x1D70750`), which every settings store
/// goes through (the init's apply, the runtime updates, the backups): its
/// last store of the video block and the `vzeroupper` after it (11 bytes).
/// The video settings start at collection `+0x450`, so the legacy UI flag is
/// at `+0x638` (settings `+0x1E8`, byte), the legacy UI size at
/// `+0x63C/+0x640` (`+0x1EC/+0x1F0`) and the output size at `+0x654/+0x658`
/// (`+0x204/+0x208`).
const SETTINGS_COPY: u32 = 0x01d7_0b98;
const STOCK_SETTINGS_COPY: &str = "9d8829e6720f7624fd7004b8905ccfd6e1d9c6610ec186100f8350e091344038";
const SETTINGS_COPY_LEN: usize = 11;
/// Padding (`int3`, 60 bytes from `0x55FF284`) between two functions, inside
/// the mapped code.
const SETTINGS_CAVE: u32 = 0x055f_f285;
const SETTINGS_CAVE_LEN: usize = 59;

/// The legacy UI size written into the settings: 3840x2160 as on Series S at
/// 2560x1440, or the wide output's own size when wider. A 16:9 legacy layout
/// mapped onto a 21:9 output stretched the picture (the fix carried over from
/// the VIctory-NVIDIA clean build; a wider SDR mode alone left the title's
/// window and upscaler 2560 wide, the seam at 74.4%).
/// Whether this output is the wide case this patch takes over: wider than the
/// stock 2560 columns, wider than 16:9, at least 1440 lines, and a mode the
/// main monitor can show 1:1 (see [`usable_here`]). Anything else keeps the
/// stock bytes; that is what makes 2560x1440 byte-identical.
pub(super) fn wide() -> bool {
    let (w, h) = size();
    if w <= DEFAULT.0 || h < DEFAULT.1 || u64::from(w) * 9 <= u64::from(h) * 16 {
        return false;
    }
    usable_here((w, h))
}

/// Keeps the output at the stock 2560x1440 for the rest of the process. Used
/// when a wide output would render a full-size scene, which the title's heaps
/// are not sized for (measured 2026-12-02: with DLSS off at 3440x1440 the
/// title stops in its scene allocator before the first frame).
pub(super) fn force_stock() {
    STOCK.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// See [`force_stock`]; read by [`size`].
static STOCK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The legacy UI size written into the settings at `output`: the stage the
/// menus, the HUD and the pause map are authored for. It is 2160 lines tall
/// and 16:9 (3840x2160, as Series S's preset has it) and its content is
/// absolute, so it must keep that height: writing the output's own size made
/// menus and map icons 1.5 times too large (`01e35e48`, `0c0d4662`). A wider
/// output widens the stage to the output's shape instead: 5160x2160 at
/// 3440x1440, which is the same 2/3 scale onto the output as 3840x2160 is at
/// 2560x1440.
fn legacy_ui_size((w, h): (u32, u32)) -> (u32, u32) {
    if h == 0 {
        return (LEGACY_UI_WIDTH, LEGACY_UI_HEIGHT);
    }
    let width = u64::from(w) * u64::from(LEGACY_UI_HEIGHT) / u64::from(h);
    let width = u32::try_from(width).unwrap_or(u32::MAX).max(LEGACY_UI_WIDTH);
    (width / 8 * 8, LEGACY_UI_HEIGHT)
}

/// The UI pool's size: two `legacy` surfaces and two `targets`, rounded up to
/// 2 MiB. The rounding is what keeps the pool's leftover under the 0x1FFFFF
/// the title's UI setup asserts on (`0x247AF25`, `int3` at `0x247AF2D`).
fn ui_pool_size(legacy: (u32, u32), targets: (u32, u32)) -> Result<u32> {
    Ok(u32::try_from(
        (ui_surface_bytes(legacy.0, legacy.1)? * 2 + ui_surface_bytes(targets.0, targets.1)? * 2)
            .next_multiple_of(2 << 20),
    )?)
}

/// Our code for the cave: the copy's store (as `vmovdqu`, the same store),
/// then the three settings as Series S's preset has them, with the legacy UI
/// size at [`legacy_ui_size`] and the output [`size`], and the jump back after
/// the patched site.
fn settings_cave_bytes() -> Result<Vec<u8>> {
    let pair = |w: u32, h: u32| (u64::from(h) << 32 | u64::from(w)).to_le_bytes();
    let (legacy_width, legacy_height) = legacy_ui_size(size());
    let mut cave = Vec::with_capacity(SETTINGS_CAVE_LEN);
    cave.extend_from_slice(&[0xc5, 0xfe, 0x7f, 0x86, 0x38, 0x06, 0, 0]); // vmovdqu [rsi+0x638], ymm0
    cave.extend_from_slice(&[0xc6, 0x86, 0x38, 0x06, 0, 0, 0x01]); // mov byte [rsi+0x638], 1
    cave.extend_from_slice(&[0x48, 0xb8]); // mov rax, legacy size
    cave.extend_from_slice(&pair(legacy_width, legacy_height));
    cave.extend_from_slice(&[0x48, 0x89, 0x86, 0x3c, 0x06, 0, 0]); // mov [rsi+0x63c], rax
    cave.extend_from_slice(&[0x48, 0xb8]); // mov rax, output size
    cave.extend_from_slice(&pair(width(), height()));
    cave.extend_from_slice(&[0x48, 0x89, 0x86, 0x54, 0x06, 0, 0]); // mov [rsi+0x654], rax
    cave.extend_from_slice(&[0xc5, 0xf8, 0x77]); // vzeroupper
    let back = i64::from(SETTINGS_COPY) + SETTINGS_COPY_LEN as i64 - (i64::from(SETTINGS_CAVE) + cave.len() as i64 + 5);
    cave.push(0xe9); // jmp back
    cave.extend_from_slice(&i32::try_from(back)?.to_le_bytes());
    ensure!(cave.len() <= SETTINGS_CAVE_LEN, "settings cave code too long");
    Ok(cave)
}

/// `jmp cave` and NOPs over the copy's last store.
fn settings_copy_bytes() -> Result<[u8; SETTINGS_COPY_LEN]> {
    let mut site = [0x90; SETTINGS_COPY_LEN];
    site[0] = 0xe9;
    let to = i64::from(SETTINGS_CAVE) - (i64::from(SETTINGS_COPY) + 5);
    site[1..5].copy_from_slice(&i32::try_from(to)?.to_le_bytes());
    Ok(site)
}

/// Bytes of one 64 KiB-aligned, 64 KiB-tiled RGBA8 UI surface.
fn ui_surface_bytes(width: u32, height: u32) -> Result<u64> {
    let texture = Texture::new(&TextureDesc {
        dimension: Dimension::Tex2d,
        width,
        height,
        depth_or_array: 1,
        mips: 1,
        format: 28,
        samples: 1,
        swizzle: Swizzle::SW_64KB_D_X,
    })
    .map_err(|error| anyhow::anyhow!("UI surface layout ({width}x{height}): {error:?}"))?;
    Ok(texture.size.next_multiple_of(64 * 1024))
}

/// Patches `image` for the output [`size`] gives (2560x1440 unless one was
/// asked for); the scene is drawn at that size, or at 1920x1080 with
/// `render_1080p`. Returns the scene's size.
pub(super) fn prepare(image: &mut PreparedImage, render_1080p: bool) -> Result<(u32, u32)> {
    ensure!(
        allow_modded() || image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "1440p output is only known for the retail build {RETAIL_BUILD} (set {ALLOW_MODDED_ENV}=1 to allow a modded copy)"
    );

    // The SDR mode is the size the title's screen and pause map are laid out
    // for. At 2560x1440 it stays at stock 3840x2160, as Series S's preset has
    // it. A wider output patches it to the output's size: with the mode left
    // at 4K and only `VICTORY_DISPLAY_MODE` (the DXGI size) at 3440x1440, the
    // title's window stayed 2560 wide and the rest of the picture was stale
    // (the seam at 74.4%, 2560/3440; issues 4015 4044 4058). The four bytes at
    // `+8` (refresh rate, format, flags) are the stock mode's and stay as they
    // are; the stock size is checked before it is overwritten.
    let mode = field::<16>(image, SDR_MODE)?;
    ensure!(same(&mode[..], STOCK_SDR_MODE), "unexpected Series X SDR mode");
    let output = size();
    if wide() {
        ensure!(
            mode[..4] == u32::to_le_bytes(3840)[..] && mode[4..8] == u32::to_le_bytes(2160)[..],
            "unexpected Series X SDR mode size"
        );
        mode[..4].copy_from_slice(&output.0.to_le_bytes());
        mode[4..8].copy_from_slice(&output.1.to_le_bytes());
    }

    // With the legacy UI flag set, the UI setup makes two legacy UI surfaces
    // and two output-sized UI targets in one pool, and asserts that no more
    // than 0x1FFFFF of it is left over (`0x247AF25`). At 2560x1440 that is
    // 3840x2160 twice and 2560x1440 twice: 0x5E00000 (94 MiB). The stock
    // Series X 64 MiB had no room for the legacy surfaces (the title's
    // allocator asserted, `int3` at `0x56A2AFD`). The targets follow the
    // presented window, so a wider output gets wide targets; sizing the pool
    // for 3440 targets while the window stayed 2560 left more than 0x1FFFFF
    // over and every start stopped at the assert (`int3` at `0x247AF2D`).
    let targets = if wide() { output } else { DEFAULT };
    let pool_size = ui_pool_size(legacy_ui_size(output), targets)?;
    let pool = field::<5>(image, UI_POOL)?;
    ensure!(*pool == [0xb9, 0, 0, 0, 4], "unexpected Series X UI pool size");
    pool[1..].copy_from_slice(&pool_size.to_le_bytes());

    // The output settings as Series S's preset has them (legacy UI flag 1,
    // legacy UI size 3840x2160 at 2560x1440, wider at a wider output), with
    // the output's size, written into the title's settings each time they are
    // stored. The rest of the preset stays Series X.
    let site = field::<SETTINGS_COPY_LEN>(image, SETTINGS_COPY)?;
    ensure!(same(&site[..], STOCK_SETTINGS_COPY), "unexpected settings copy");
    let cave = field::<SETTINGS_CAVE_LEN>(image, SETTINGS_CAVE)?;
    ensure!(cave.iter().all(|b| *b == 0xcc), "settings cave is not free padding");
    let code = settings_cave_bytes()?;
    cave[..code.len()].copy_from_slice(&code);
    *field::<SETTINGS_COPY_LEN>(image, SETTINGS_COPY)? = settings_copy_bytes()?;

    let scale = field::<4>(image, TEMPORAL_SCALE)?;
    ensure!(*scale == (2.0f32 / 3.0).to_le_bytes(), "unexpected Series X temporal scene scale");
    // The 1080p scene is 16:9: the scale is one number for both axes, so at a
    // 21:9 output it would render 1920x804 and be stretched back up. Ignored
    // there, with a line, rather than made anamorphic.
    if render_1080p && wide() {
        eprintln!("display        VICTORY_RENDER_1080P is ignored at a wide output; the scene is the output's size");
    }
    let render_1080p = render_1080p && !wide();
    let (render_width, render_height) = if render_1080p { (1920, 1080) } else { (output.0, output.1) };
    *scale = (render_width as f32 / output.0 as f32).to_le_bytes();
    // The Settings preview panels' viewport (`0x58048D4`) loads the legacy
    // UI size, which is right with the legacy flag set: left stock (it is the
    // widened 2160-line stage at a wide output, like the menus).
    Ok((render_width, render_height))
}

/// The title's renderer selection: `mov eax, 6; cmovne eax, ecx` (the
/// title's own temporal pass, or on Series S with the upscaler there the
/// FidelityFX path, 7).
const RENDERER_SELECTION: u32 = 0x007e_9421;
const STOCK_RENDERER_SELECTION: &str = "f0633abf37df17124108b1e37be64645bd4b2412b0524c2f89334f22bd948464";
/// The FidelityFX path's render size: the console check's result (Series S)
/// is noted as the FidelityFX quality mode and picks the scaled branch
/// (`movzx eax, al; mov [r14+0x90], eax; test al, al; jne`), whose scale
/// multiplies the output size.
const UPSCALER_SIZING: u32 = 0x028e_f69a;
const STOCK_UPSCALER_SIZING: &str = "2ae2ac102d12ca003cb218413ef018e4dba68fc2003654a30c1743e13a820ffd";
/// The native branch's load of 1.0, and the scaled branch's of the scale.
const NATIVE_LOAD: u32 = 0x028e_f6a8;
const STOCK_NATIVE_LOAD: &str = "2579c24601d173b086a8136edf54ffd82720e6bf186f9139274bb09a45ddadf5";
const SCALED_LOAD: u32 = 0x028e_f6b2;
const STOCK_SCALED_LOAD: &str = "e218882c95d2e16163a409d55b3451519414eb87c4d6220785dc09852d4e14f4";
/// The scale the scaled branch loads (shared with other code: not written).
const UPSCALER_SCALE: u32 = 0x0615_d95c;

/// `VICTORY_RENDERER_TEMPORAL=1`: the title's own temporal pass (renderer 6)
/// every time, also where it takes its FidelityFX path without DLSS (Series
/// S): the scene stays at the title's own size (720p for 1080p) and its
/// temporal pass scales it up, in place of the shipping FSR4 network, which
/// took about 3.4 ms of an RTX 3060's frame at 720p to 1080p (the title's
/// temporal resolve, 1.6 ms).
pub(super) fn prepare_temporal(image: &mut PreparedImage) -> Result<()> {
    ensure!(
        image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "the renderer selection is only known for the retail build {RETAIL_BUILD}"
    );
    ensure!(same(&field::<8>(image, RENDERER_SELECTION)?[..], STOCK_RENDERER_SELECTION), "unexpected renderer selection");
    *field::<8>(image, RENDERER_SELECTION)? = [0xb8, 6, 0, 0, 0, 0x90, 0x90, 0x90];
    Ok(())
}

/// Makes the title render through its FidelityFX upscaler path (renderer 7,
/// as Series S does) with the scene at `mode`'s scale of the output, so that
/// DLSS can take its upscale dispatches over (`victory_hle::modules::fidelityfx`).
/// On Series X the stock title uses its own temporal pass instead and never
/// loads its upscaler. The FidelityFX quality mode the title notes is
/// `mode`'s; the temporal scene scale (the title's own pass, and
/// `prepare`'s 1440p patch) is set to the same scale, as the stock Series X
/// image pairs them (2/3 each). Every patched instruction is checked against
/// the stock bytes first; nothing is written if one differs.
///
/// From DexNom's fork (DexNom/VIctory, `apps/victory/src/native_1440p.rs`,
/// `prepare_fsr_4k`, GPL-3.0-or-later), there for a 4K output; kept here
/// with the 1440p one.
pub(super) fn prepare_upscaler(image: &mut PreparedImage, mode: Mode) -> Result<()> {
    ensure!(
        allow_modded() || image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "the upscaler path is only known for the retail build {RETAIL_BUILD} (set {ALLOW_MODDED_ENV}=1 to allow a modded copy)"
    );
    ensure!(same(&field::<8>(image, RENDERER_SELECTION)?[..], STOCK_RENDERER_SELECTION), "unexpected renderer selection");
    ensure!(same(&field::<14>(image, UPSCALER_SIZING)?[..], STOCK_UPSCALER_SIZING), "unexpected upscaler render size selection");
    ensure!(same(&field::<10>(image, NATIVE_LOAD)?[..], STOCK_NATIVE_LOAD), "unexpected upscaler native scale load");
    ensure!(same(&field::<8>(image, SCALED_LOAD)?[..], STOCK_SCALED_LOAD), "unexpected upscaler scaled load");
    ensure!(*field::<4>(image, UPSCALER_SCALE)? == (2.0f32 / 3.0).to_le_bytes(), "unexpected upscaler scale");
    let temporal = f32::from_le_bytes(*field::<4>(image, TEMPORAL_SCALE)?);
    ensure!(
        temporal == 2.0 / 3.0 || temporal == 1.0,
        "unexpected temporal scene scale {temporal} (stock 2/3, or 1 with the 1440p output)"
    );
    // Renderer 7 every time it is asked (the console check has run).
    *field::<8>(image, RENDERER_SELECTION)? = [0xb8, 7, 0, 0, 0, 0x90, 0x90, 0x90];
    // `mov eax, mode; mov [r14+0x90], eax; jmp scaled`.
    *field::<14>(image, UPSCALER_SIZING)? = [0xb8, mode.ffx_mode(), 0, 0, 0, 0x41, 0x89, 0x86, 0x90, 0, 0, 0, 0xeb, 0x0a];
    if mode != Mode::Quality {
        // The jump leaves the native branch unreached: its load's operand
        // becomes a literal of ours, which the scaled branch loads.
        let literal = NATIVE_LOAD + 4;
        *field::<4>(image, literal)? = mode.scale().to_le_bytes();
        let displacement = literal as i32 - (SCALED_LOAD as i32 + 8);
        *field::<4>(image, SCALED_LOAD + 4)? = displacement.to_le_bytes();
    }
    *field::<4>(image, TEMPORAL_SCALE)? = mode.scale().to_le_bytes();
    Ok(())
}

/// The scene at the output's size with no upscaler (`VICTORY_NATIVE_4K=1`
/// on Series X, DLSS off): the stock path is left as it is, its own
/// temporal pass still resolves the picture, and only that pass's scene
/// scale goes from 2/3 (a 2560x1440 scene for the 3840x2160 output) to 1.
/// A scene of that size needs `heap_budget`'s room. Checked against the
/// stock value first.
pub(super) fn prepare_native_scene(image: &mut PreparedImage) -> Result<()> {
    ensure!(
        image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "the full-size scene is only known for the retail build {RETAIL_BUILD}"
    );
    let scale = field::<4>(image, TEMPORAL_SCALE)?;
    ensure!(*scale == (2.0f32 / 3.0).to_le_bytes(), "unexpected Series X temporal scene scale");
    *scale = 1.0f32.to_le_bytes();
    Ok(())
}

fn field<const N: usize>(image: &mut PreparedImage, rva: u32) -> Result<&mut [u8; N]> {
    let offset = image.info.rva_to_file_offset(rva).context("display profile field missing")? as usize;
    image
        .bytes
        .get_mut(offset..offset + N)
        .context("incomplete display profile field")?
        .try_into()
        .context("invalid display profile field length")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With the retail executable named by `VICTORY_DISPLAY_PROFILE_TEST_IMAGE`
    /// (not part of the repository): the four fields hold what a 1440p
    /// output needs, for both scene sizes; without it, nothing is checked.
    #[test]
    fn the_output_follows_the_monitor_shape() {
        assert_eq!(for_monitor((1920, 1080)), (2560, 1440));
        assert_eq!(for_monitor((3840, 2160)), (2560, 1440));
        assert_eq!(for_monitor((3440, 1440)), (3440, 1440));
        assert_eq!(for_monitor((5120, 1440)), (5120, 1440));
        assert_eq!(for_monitor((5120, 2160)), (3408, 1440));
        assert_eq!(for_monitor((3840, 1820)), (3032, 1440));
        assert_eq!(for_monitor((0, 0)), (2560, 1440));
        // Below 1440 lines or taller than 16:9: 2560x1440, which starts.
        assert_eq!(for_monitor((2560, 1080)), (2560, 1440));
        assert_eq!(for_monitor((3840, 1080)), (2560, 1440));
        assert_eq!(for_monitor((4096, 1152)), (2560, 1440));
        assert_eq!(for_monitor((2752, 1152)), (2560, 1440));
        assert_eq!(for_monitor((1920, 1200)), (2560, 1440));
        assert_eq!(for_monitor((2560, 1600)), (2560, 1440));
        assert_eq!(for_monitor((3840, 2400)), (2560, 1440));
    }

    #[test]
    fn patches_the_retail_image_for_1440p() {
        let Some(path) = std::env::var_os("VICTORY_DISPLAY_PROFILE_TEST_IMAGE") else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        let output = size();
        let scenes = if wide() { vec![(false, output)] } else { vec![(false, output), (true, (1920, 1080))] };
        for (render_1080p, scene) in scenes {
            let mut image = victory_loader::prepare(&bytes).unwrap();
            assert_eq!(prepare(&mut image, render_1080p).unwrap(), scene);
            let mode = *field::<16>(&mut image, SDR_MODE).unwrap();
            if wide() {
                assert_eq!(mode[..4], output.0.to_le_bytes()[..]);
                assert_eq!(mode[4..8], output.1.to_le_bytes()[..]);
            } else {
                assert!(same(&mode[..], STOCK_SDR_MODE));
            }
            let scale = f32::from_le_bytes(*field::<4>(&mut image, TEMPORAL_SCALE).unwrap());
            assert_eq!((output.0 as f32 * scale) as u32, scene.0);
            // The UI pool holds two legacy surfaces and two output-sized targets.
            let targets = if wide() { output } else { DEFAULT };
            let pool = *field::<5>(&mut image, UI_POOL).unwrap();
            assert_eq!(pool[0], 0xb9);
            assert_eq!(u32::from_le_bytes(pool[1..].try_into().unwrap()), ui_pool_size(legacy_ui_size(output), targets).unwrap());
            // The settings copy jumps to the cave, whose jump comes back
            // right after the patched site.
            assert_eq!(*field::<SETTINGS_COPY_LEN>(&mut image, SETTINGS_COPY).unwrap(), settings_copy_bytes().unwrap());
            let code = settings_cave_bytes().unwrap();
            let cave = *field::<SETTINGS_CAVE_LEN>(&mut image, SETTINGS_CAVE).unwrap();
            assert_eq!(cave[..code.len()], code[..]);
            let back = i32::from_le_bytes(code[code.len() - 4..].try_into().unwrap());
            assert_eq!((SETTINGS_CAVE + code.len() as u32).wrapping_add_signed(back), SETTINGS_COPY + SETTINGS_COPY_LEN as u32);
            // Patched once, the image is no longer the stock one: refused.
            assert!(prepare(&mut image, render_1080p).is_err());
        }
    }

    /// With the retail executable (as above): renderer 6 every time, and a
    /// second patch refused (the bytes are no longer the stock ones).
    #[test]
    fn patches_the_renderer_to_its_temporal_pass() {
        let Some(path) = std::env::var_os("VICTORY_DISPLAY_PROFILE_TEST_IMAGE") else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        let mut image = victory_loader::prepare(&bytes).unwrap();
        prepare_temporal(&mut image).unwrap();
        assert_eq!(*field::<8>(&mut image, RENDERER_SELECTION).unwrap(), [0xb8, 6, 0, 0, 0, 0x90, 0x90, 0x90]);
        assert!(prepare_temporal(&mut image).is_err());
    }

    /// With the retail executable (as above): the upscaler path at each
    /// scale, alone (4K output) and after the 1440p patch; the scaled
    /// branch then loads the mode's scale and the noted mode is its
    /// FidelityFX mode.
    #[test]
    fn patches_the_upscaler_path() {
        let Some(path) = std::env::var_os("VICTORY_DISPLAY_PROFILE_TEST_IMAGE") else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        for native in [false, true] {
            for mode in [Mode::Dlaa, Mode::Quality, Mode::Balanced, Mode::Performance, Mode::UltraPerformance] {
                let mut image = victory_loader::prepare(&bytes).unwrap();
                if native {
                    prepare(&mut image, false).unwrap();
                }
                prepare_upscaler(&mut image, mode).unwrap();
                assert_eq!(*field::<8>(&mut image, RENDERER_SELECTION).unwrap(), [0xb8, 7, 0, 0, 0, 0x90, 0x90, 0x90]);
                let sizing = *field::<14>(&mut image, UPSCALER_SIZING).unwrap();
                assert_eq!(sizing[1], mode.ffx_mode());
                assert_eq!(sizing[12..], [0xeb, 0x0a]);
                // The jump lands on the scaled load.
                assert_eq!(UPSCALER_SIZING + 14 + 0x0a, SCALED_LOAD);
                let disp = i32::from_le_bytes(*field::<4>(&mut image, SCALED_LOAD + 4).unwrap());
                let loaded = (SCALED_LOAD + 8).wrapping_add_signed(disp);
                assert_eq!(f32::from_le_bytes(*field::<4>(&mut image, loaded).unwrap()), mode.scale());
                assert_eq!(f32::from_le_bytes(*field::<4>(&mut image, TEMPORAL_SCALE).unwrap()), mode.scale());
                // The shared constant stays as it was.
                assert_eq!(*field::<4>(&mut image, UPSCALER_SCALE).unwrap(), (2.0f32 / 3.0).to_le_bytes());
                // Patched once, refused.
                assert!(prepare_upscaler(&mut image, mode).is_err());
            }
        }
    }

    /// With the retail executable (as above): the full-size scene changes
    /// the temporal scene scale alone, and is refused once it is set.
    #[test]
    fn patches_the_native_scene() {
        let Some(path) = std::env::var_os("VICTORY_DISPLAY_PROFILE_TEST_IMAGE") else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        let mut image = victory_loader::prepare(&bytes).unwrap();
        let stock = image.bytes.clone();
        prepare_native_scene(&mut image).unwrap();
        assert_eq!(f32::from_le_bytes(*field::<4>(&mut image, TEMPORAL_SCALE).unwrap()), 1.0);
        let changed = stock.iter().zip(&image.bytes).filter(|(a, b)| a != b).count();
        assert!((1..=4).contains(&changed));
        assert!(prepare_native_scene(&mut image).is_err());
    }

    #[test]
    fn the_legacy_stage_keeps_its_height_and_the_pool_follows() {
        // The authored stage: 2160 lines, 16:9 at 2560x1440, widened to the
        // output's shape rather than made shorter.
        assert_eq!(legacy_ui_size((2560, 1440)), (3840, 2160));
        assert_eq!(legacy_ui_size((3440, 1440)), (5160, 2160));
        assert_eq!(legacy_ui_size((5120, 1440)), (7680, 2160));
        // Two legacy surfaces and two targets, rounded to 2 MiB: the stock
        // 0x5E00000 the fixture test has always pinned, and 0x8000000 wide.
        assert_eq!(ui_pool_size((3840, 2160), (2560, 1440)).unwrap(), 0x05e0_0000);
        assert_eq!(ui_pool_size((5160, 2160), (3440, 1440)).unwrap(), 0x0800_0000);
    }
}
