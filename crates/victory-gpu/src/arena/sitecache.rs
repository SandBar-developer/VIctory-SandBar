//! The places the arena hooks patched (`super::hooks`), kept between starts
//! (`VICTORY_ARENA_HOOK_CACHE`, on with the hooks unless `0`): one file per
//! title image in `VICTORY_HOME` or `%LOCALAPPDATA%\victory`, under
//! `hook-sites\<key>.txt`, the key a hash of the image's headers (its base
//! left out), so each title, and each version of it, has its own. A line is a
//! place's offset in its image and its instruction's bytes (a span's, all of
//! them: `super::spans`), both in hex.
//!
//! When an image's first place is queued, the places its file names are
//! queued with it, those whose bytes are still the ones written, so the first
//! patch batch (while loading) takes every place earlier runs found, and the
//! game is stopped for new places only. A place whose bytes differ is left to
//! its faults. Nothing of it is ever part of the repository or a release.

use std::collections::HashSet;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::sync::{Mutex, OnceLock};

/// Whether patched places are kept and read back.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| super::hooks::on() && std::env::var("VICTORY_ARENA_HOOK_CACHE").map_or(true, |v| v.trim() != "0"))
}

/// Images whose file was read: base and size, for the fault path (no lock).
const SEEN_MAX: usize = 32;
static SEEN: [(AtomicUsize, AtomicUsize); SEEN_MAX] = [const { (AtomicUsize::new(0), AtomicUsize::new(0)) }; SEEN_MAX];
static SEEN_COUNT: AtomicUsize = AtomicUsize::new(0);
/// Instructions of images not yet read, taken at the next patch batch.
static NEW: Mutex<Vec<usize>> = Mutex::new(Vec::new());
static HAS_NEW: AtomicBool = AtomicBool::new(false);

struct Image {
    base: usize,
    size: usize,
    file: Option<PathBuf>,
    known: HashSet<u32>,
}
static IMAGES: Mutex<Vec<Image>> = Mutex::new(Vec::new());

static SAVED: AtomicU64 = AtomicU64::new(0);

/// An instruction queued at its fault (`super::hooks::fault`): its image is
/// read at the next batch if it is new. Cheap: a scan of a few ranges.
pub(crate) fn note(rip: usize) {
    if !on() {
        return;
    }
    let n = SEEN_COUNT.load(Acquire).min(SEEN_MAX);
    if SEEN[..n].iter().any(|(b, s)| rip.wrapping_sub(b.load(Relaxed)) < s.load(Relaxed)) {
        return;
    }
    let mut new = NEW.lock().unwrap_or_else(|e| e.into_inner());
    if new.len() < 256 {
        new.push(rip);
    }
    HAS_NEW.store(true, Release);
}

fn home() -> Option<PathBuf> {
    let set = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    set("VICTORY_HOME").or_else(|| set("LOCALAPPDATA").map(|base| base.join("victory"))).map(|h| h.join("hook-sites"))
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

/// The key of headers `head` (a PE32+ image's): their hash with the image base
/// field zeroed (it is the base the image was put at), and the image's size.
pub(crate) fn key_of(head: &[u8]) -> Option<(u64, usize)> {
    let u32_at = |at: usize| head.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize);
    if head.get(..2) != Some(b"MZ") {
        return None;
    }
    let pe = u32_at(0x3c)?;
    if head.get(pe..pe + 4) != Some(b"PE\0\0") {
        return None;
    }
    let opt = pe + 24;
    if head.get(opt..opt + 2) != Some(&[0x0b, 0x02]) {
        return None;
    }
    let size = u32_at(opt + 56)?;
    let headers = u32_at(opt + 60)?.min(head.len());
    if headers <= opt + 32 {
        return None;
    }
    let mut copy = head[..headers].to_vec();
    copy[opt + 24..opt + 32].fill(0);
    Some((fnv(&copy), size))
}

/// The image `at` lies in: its base, size and key.
fn image_of(at: usize) -> Option<(usize, usize, u64)> {
    use windows_sys::Win32::System::Diagnostics::Debug::RtlLookupFunctionEntry;
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
    let mut bases = Vec::with_capacity(2);
    let mut base = 0u64;
    // SAFETY: looks the address up in the registered unwind tables.
    if !unsafe { RtlLookupFunctionEntry(at as u64, &mut base, std::ptr::null_mut()) }.is_null() && base != 0 {
        bases.push(base as usize);
    }
    // SAFETY: a query of our own address space into a local.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) } != 0 {
        bases.push(info.AllocationBase as usize);
    }
    for base in bases {
        let mut head = vec![0u8; 4096];
        let n = super::hooks::read(base, &mut head);
        if let Some((key, size)) = key_of(&head[..n])
            && at.wrapping_sub(base) < size
        {
            return Some((base, size, key));
        }
    }
    None
}

/// `rva hex` lines: the offset and the bytes.
pub(crate) fn parse_line(line: &str) -> Option<(u32, Vec<u8>)> {
    let (rva, hex) = line.trim().split_once(' ')?;
    let rva = u32::from_str_radix(rva, 16).ok()?;
    let hex = hex.trim();
    if hex.len() % 2 != 0 || hex.is_empty() || hex.len() > 32 {
        return None;
    }
    let bytes = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok()).collect::<Option<Vec<u8>>>()?;
    Some((rva, bytes))
}

pub(crate) fn format_line(rva: u32, bytes: &[u8]) -> String {
    let mut s = format!("{rva:x} ");
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// `VICTORY_ARENA_HOOK_CACHE_AT_LOAD=1` (off by default): an image's file is
/// read when the image is first seen among the loaded ones, not at its first
/// fault.
///
/// Why: an image whose first fault comes late (one of 210 known places had
/// its first in one run of four) had all its places patched in the middle of
/// play, with the threads stopped, where they could have gone with the batch
/// made while loading.
fn at_load_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| on() && crate::switch::on("VICTORY_ARENA_HOOK_CACHE_AT_LOAD"))
}

/// The keys that have a file, read once ([`at_load_on`]).
fn filed() -> &'static HashSet<u64> {
    static KEYS: OnceLock<HashSet<u64>> = OnceLock::new();
    KEYS.get_or_init(|| {
        let names = home().and_then(|d| std::fs::read_dir(d).ok()).into_iter().flatten().flatten();
        names
            .filter_map(|e| {
                let name = e.file_name();
                u64::from_str_radix(name.to_str()?.strip_suffix(".txt")?, 16).ok()
            })
            .collect()
    })
}

/// The loaded images not looked at yet that have a file: base, size, key
/// ([`at_load_on`]). At most twice a second; a list of the modules, and the
/// headers of the new ones.
fn loaded_with_files(images: &[Image]) -> Vec<(usize, usize, u64)> {
    use windows_sys::Win32::System::ProcessStatus::K32EnumProcessModules;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    static NEXT_MS: AtomicU64 = AtomicU64::new(0);
    static LOOKED: Mutex<Option<HashSet<usize>>> = Mutex::new(None);
    static BEGAN: OnceLock<std::time::Instant> = OnceLock::new();
    let now = BEGAN.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64;
    if filed().is_empty() || now < NEXT_MS.load(Relaxed) {
        return Vec::new();
    }
    NEXT_MS.store(now + 500, Relaxed);
    let mut modules = vec![std::ptr::null_mut(); 2048];
    let mut bytes = 0u32;
    // SAFETY: fills our own array with at most its size in bytes.
    let ok = unsafe { K32EnumProcessModules(GetCurrentProcess(), modules.as_mut_ptr(), (modules.len() * size_of::<usize>()) as u32, &mut bytes) };
    if ok == 0 {
        return Vec::new();
    }
    modules.truncate(bytes as usize / size_of::<usize>());
    let mut looked = LOOKED.lock().unwrap_or_else(|e| e.into_inner());
    let looked = looked.get_or_insert_with(HashSet::new);
    let mut found = Vec::new();
    for base in modules.into_iter().map(|m| m as usize) {
        if !looked.insert(base) || images.iter().any(|i| i.base == base) {
            continue;
        }
        let mut head = vec![0u8; 4096];
        let n = super::hooks::read(base, &mut head);
        if let Some((key, size)) = key_of(&head[..n])
            && filed().contains(&key)
        {
            found.push((base, size, key));
        }
    }
    found
}

/// Reads the files of images first met since the last batch, and queues
/// their places (`super::hooks::queue_cached`). Called by the patch batch,
/// before it takes the queue.
pub(crate) fn take_new() {
    if !on() {
        return;
    }
    let early = at_load_on();
    if !HAS_NEW.swap(false, AcqRel) && !early {
        return;
    }
    let rips = std::mem::take(&mut *NEW.lock().unwrap_or_else(|e| e.into_inner()));
    let mut images = IMAGES.lock().unwrap_or_else(|e| e.into_inner());
    if early {
        for (base, size, key) in loaded_with_files(&images) {
            read_image(&mut images, base, size, key, "at its load");
        }
    }
    for rip in rips {
        if images.iter().any(|i| rip.wrapping_sub(i.base) < i.size) {
            continue;
        }
        let Some((base, size, key)) = image_of(rip) else {
            continue;
        };
        read_image(&mut images, base, size, key, "at its first fault");
    }
}

/// The file of the image at `base` read and its places queued.
fn read_image(images: &mut Vec<Image>, base: usize, size: usize, key: u64, when: &str) {
    let file = home().map(|d| d.join(format!("{key:016x}.txt")));
    let (mut known, mut queued, mut stale) = (HashSet::new(), 0u32, 0u32);
    if let Some(text) = file.as_ref().and_then(|f| std::fs::read_to_string(f).ok()) {
        for (rva, bytes) in text.lines().filter_map(parse_line) {
            if (rva as usize) >= size || !known.insert(rva) {
                continue;
            }
            if super::hooks::queue_cached(base + rva as usize, &bytes) {
                queued += 1;
            } else {
                stale += 1;
            }
        }
    }
    tracing::info!(
        "arena hook sites (VICTORY_ARENA_HOOK_CACHE) of the image at {base:#x}, read {when}: {} known, {queued} queued now, {stale} not (bytes changed or patched); {}",
        known.len(),
        file.as_ref().map_or_else(|| "no folder to keep them in".to_owned(), |f| f.display().to_string()),
    );
    let n = SEEN_COUNT.load(Acquire);
    if n < SEEN_MAX {
        SEEN[n].0.store(base, Relaxed);
        SEEN[n].1.store(size, Relaxed);
        SEEN_COUNT.store(n + 1, Release);
    }
    images.push(Image { base, size, file, known });
}

/// Places patched by a batch: `(at, the instruction's bytes)`. Those not yet
/// in their image's file are added to it.
pub(crate) fn patched(done: &[(usize, Vec<u8>)]) {
    if !on() || done.is_empty() {
        return;
    }
    let mut images = IMAGES.lock().unwrap_or_else(|e| e.into_inner());
    for image in images.iter_mut() {
        let lines: Vec<String> = done
            .iter()
            .filter(|(at, _)| at.wrapping_sub(image.base) < image.size)
            .filter_map(|(at, bytes)| {
                let rva = (at - image.base) as u32;
                image.known.insert(rva).then(|| format_line(rva, bytes))
            })
            .collect();
        let Some(file) = &image.file else {
            continue;
        };
        if lines.is_empty() {
            continue;
        }
        if let Some(dir) = file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let wrote = std::fs::OpenOptions::new().create(true).append(true).open(file).and_then(|mut f| {
            let mut text = lines.join("\n");
            text.push('\n');
            f.write_all(text.as_bytes())
        });
        if wrote.is_ok() {
            SAVED.fetch_add(lines.len() as u64, Relaxed);
        }
    }
}

/// Places added to the files this run.
pub(crate) fn saved() -> u64 {
    SAVED.load(Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_reads_back_as_written() {
        let line = format_line(0x1a2b3c, &[0x48, 0x89, 0x0c, 0x24]);
        assert_eq!(line, "1a2b3c 48890c24");
        assert_eq!(parse_line(&line), Some((0x1a2b3c, vec![0x48, 0x89, 0x0c, 0x24])));
        assert_eq!(parse_line("zz 00"), None);
        assert_eq!(parse_line("10 0"), None);
        assert_eq!(parse_line("10"), None);
    }

    #[test]
    fn the_key_leaves_the_base_out() {
        let mut head = vec![0u8; 0x400];
        head[..2].copy_from_slice(b"MZ");
        head[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        head[0x80..0x84].copy_from_slice(b"PE\0\0");
        let opt = 0x80 + 24;
        head[opt..opt + 2].copy_from_slice(&[0x0b, 0x02]);
        head[opt + 56..opt + 60].copy_from_slice(&0x20_0000u32.to_le_bytes());
        head[opt + 60..opt + 64].copy_from_slice(&0x400u32.to_le_bytes());
        head[opt + 24..opt + 32].copy_from_slice(&0x1_4000_0000u64.to_le_bytes());
        let (a, size) = key_of(&head).unwrap();
        assert_eq!(size, 0x20_0000);
        head[opt + 24..opt + 32].copy_from_slice(&0x7ff6_0000_0000u64.to_le_bytes());
        assert_eq!(key_of(&head).unwrap().0, a);
        head[0x88] ^= 1; // the time stamp: another version
        assert_ne!(key_of(&head).unwrap().0, a);
        assert_eq!(key_of(b"MZ"), None);
    }
}
