//! `VICTORY_POOL_ALLOCS=1` (off by default; a measurement): the pieces the
//! title's allocators hand out of the memory the card reads, by the code
//! that asked for them, and what each piece's 64-byte lines are used for:
//! written by the title's own bookkeeping (the lines a store that reads what
//! it changes noted, `super::hooks` with `VICTORY_ARENA_STORE_SHAPES=1`),
//! read by the card (`super::mirror::card_reads`, with
//! `VICTORY_ARENA_COVER_STATS=1`), both, or neither.
//!
//! Why: the title's CPU objects (headers with counts and marks) share pages
//! with what the card draws from, so every such page is kept twice, in the
//! PC's memory and on the card. Whether the two kinds can be told apart per
//! piece (by who asks for it) decides whether its allocator can be given two
//! ranges, one of each kind. A piece with lines of both kinds cannot be
//! split by any allocator.
//!
//! The pieces are told by whoever sees the allocator ([`allocated`],
//! [`freed`]): `crate::heapclass`'s hooks of the title's two heaps, with
//! `VICTORY_HEAP_CLASSES=classes` (the allocator's number is then the heap
//! times 16 plus the CPU access the title declared, 0 the card only, 1 the
//! CPU writes, 2 reads back, 3 both; [`UNKNOWN`] for a piece that came some
//! other way). Nothing here knows the title. The callers are kept as
//! addresses and written to the log as offsets in their image: the log is
//! local, never part of the repository.

use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Mutex, OnceLock};

const PAGE: usize = 64 << 10;
const LINE: usize = 64;
const WORDS: usize = PAGE / LINE / 64;
/// The callers kept of each piece.
pub(crate) const DEEP: usize = 3;

/// A piece whose heap and declared access are not known.
pub(crate) const UNKNOWN: u8 = 255;

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_POOL_ALLOCS"))
}

/// A piece handed out: its size, the allocator that gave it (the wrapper's
/// number), and who asked (the caller's number in [`State::callers`]).
#[derive(Clone)]
struct Piece {
    size: usize,
    caller: u32,
}

/// What one chain of callers asked for, since the start.
#[derive(Default, Clone)]
struct Asked {
    chain: [usize; DEEP],
    allocator: u8,
    count: u64,
    bytes: u64,
    least: usize,
    most: usize,
}

#[derive(Default, Clone)]
struct State {
    live: HashMap<usize, Piece>,
    callers: Vec<Asked>,
    by_chain: HashMap<([usize; DEEP], u8), u32>,
    /// By physical page (`crate::inplace::page_at`): the lines the title's
    /// bookkeeping stores noted, ever.
    cpu: HashMap<(usize, u64), Box<[u64; WORDS]>>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
/// Pieces handed out and taken back, and those taken back that were not known.
static COUNTS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    f(STATE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default))
}

/// Allocator `allocator` handed out `[at, at + size)` to the code at `chain`
/// (return addresses, the nearest first; 0 where there is none).
pub(crate) fn allocated(allocator: u8, at: usize, size: usize, chain: [usize; DEEP]) {
    if at == 0 || size == 0 {
        return;
    }
    COUNTS[0].fetch_add(1, Relaxed);
    with(|s| {
        let next = s.callers.len() as u32;
        let caller = *s.by_chain.entry((chain, allocator)).or_insert(next);
        if caller == next {
            s.callers.push(Asked { chain, allocator, least: usize::MAX, ..Default::default() });
        }
        let asked = &mut s.callers[caller as usize];
        asked.count += 1;
        asked.bytes += size as u64;
        asked.least = asked.least.min(size);
        asked.most = asked.most.max(size);
        // (What an earlier piece left there is not this one's.)
        unmark(s, at, size);
        s.live.insert(at, Piece { size, caller });
    });
}

/// The bookkeeping marks of `[at, at + size)` taken away: the piece there is
/// gone, or new (where its pages are shown now; a page not shown keeps its).
fn unmark(s: &mut State, at: usize, size: usize) {
    if s.cpu.is_empty() {
        return;
    }
    let end = at.saturating_add(size);
    let mut page = at & !(PAGE - 1);
    while page < end {
        let (from, to) = (at.max(page), end.min(page + PAGE));
        if let Some(bits) = crate::inplace::page_at(page).and_then(|key| s.cpu.get_mut(&key)) {
            for line in (from - page) / LINE..=(to - 1 - page) / LINE {
                bits[line / 64] &= !(1 << (line % 64));
            }
        }
        page += PAGE;
    }
}

/// The piece at `at` was given back.
pub(crate) fn freed(at: usize) {
    if at == 0 {
        return;
    }
    let known = with(|s| match s.live.remove(&at) {
        Some(piece) => {
            unmark(s, at, piece.size);
            true
        }
        None => false,
    });
    COUNTS[if known { 1 } else { 2 }].fetch_add(1, Relaxed);
}

/// A store of the title's bookkeeping (one that reads what it changes) noted
/// line `line` of the page shown at `view` (`super::hooks`' sweep).
pub(crate) fn cpu_line(view: usize, line: usize) {
    if !on() || line >= PAGE / LINE {
        return;
    }
    let Some(key) = crate::inplace::page_at(view & !(PAGE - 1)) else {
        return;
    };
    with(|s| s.cpu.entry(key).or_insert_with(|| Box::new([0; WORDS]))[line / 64] |= 1 << (line % 64));
}

/// A piece's lines by kind: the title's bookkeeping alone, read by the card
/// alone, both, neither; and those on a page not shown in the arena.
#[derive(Default, Clone, Copy)]
struct Lines {
    cpu: u64,
    card: u64,
    both: u64,
    neither: u64,
    outside: u64,
}

fn lines_of(s: &State, at: usize, size: usize) -> Lines {
    let mut out = Lines::default();
    let end = at.saturating_add(size);
    let mut page = at & !(PAGE - 1);
    while page < end {
        let (from, to) = (at.max(page), end.min(page + PAGE));
        let lines = (from - page) / LINE..=(to - 1 - page) / LINE;
        let arena = crate::inplace::pages_of(page).into_iter().find(|&v| super::holds_block(v / PAGE));
        let cpu = crate::inplace::page_at(page).and_then(|key| s.cpu.get(&key));
        // (Asked once for the page where the card reads none of it.)
        let none = arena.is_some_and(|arena| super::mirror::card_reads(arena, arena + PAGE) != Some(true));
        for line in lines {
            let Some(arena) = arena else {
                out.outside += 1;
                continue;
            };
            let is_cpu = cpu.is_some_and(|bits| bits[line / 64] >> (line % 64) & 1 != 0);
            let is_card = !none && super::mirror::card_reads(arena + line * LINE, arena + line * LINE + LINE) == Some(true);
            match (is_cpu, is_card) {
                (true, false) => out.cpu += 1,
                (false, true) => out.card += 1,
                (true, true) => out.both += 1,
                (false, false) => out.neither += 1,
            }
        }
        page += PAGE;
    }
    out
}

/// The pieces held now that lie over each of `parts` (`len` bytes each, by
/// address in any view of their page), for the local log: the allocator's
/// number, the size, where the part begins in the piece, and who asked.
pub(crate) fn over(parts: &[usize], len: usize) -> Vec<Vec<String>> {
    let mut out = vec![Vec::new(); parts.len()];
    if !on() {
        return out;
    }
    let mut wanted: HashMap<(usize, u64), Vec<(usize, usize)>> = HashMap::new();
    for (i, &part) in parts.iter().enumerate() {
        if let Some(key) = crate::inplace::page_at(part & !(PAGE - 1)) {
            wanted.entry(key).or_default().push((i, part & (PAGE - 1)));
        }
    }
    let (live, callers) = with(|s| (s.live.clone(), s.callers.clone()));
    for (&at, piece) in &live {
        let end = at.saturating_add(piece.size);
        let mut page = at & !(PAGE - 1);
        while page < end {
            if let Some(found) = crate::inplace::page_at(page).and_then(|key| wanted.get(&key)) {
                for &(i, offset) in found {
                    let part = page + offset;
                    if part < end && part + len > at {
                        let asked = &callers[piece.caller as usize];
                        let chain: Vec<String> = asked.chain.iter().map(|&c| place(c)).collect();
                        out[i].push(format!(
                            "allocator {} piece of {} bytes, the part at {:+#x} of it, asked by {}",
                            asked.allocator,
                            piece.size,
                            part as i64 - at as i64,
                            chain.join(" < ")
                        ));
                    }
                }
            }
            page += PAGE;
        }
    }
    out
}

/// `at` as an offset in its image (`image+0x…`), for the local log.
fn place(at: usize) -> String {
    if at == 0 {
        return "-".into();
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Diagnostics::Debug::RtlPcToFileHeader;
        let mut base = std::ptr::null_mut();
        // SAFETY: looks an address up among the loaded images.
        if !unsafe { RtlPcToFileHeader(at as *const _, &mut base) }.is_null() && !base.is_null() {
            return format!("{:#x}+{:#x}", base as usize, at - base as usize);
        }
    }
    format!("{at:#x}")
}

/// The line of the pieces now held, by who asked for them: the largest
/// holders, each with its pieces' lines by kind, and how many of its pieces
/// hold lines of the title's bookkeeping and lines the card reads together.
///
/// Every 15 s, from a copy of what is kept, on a thread of its own: the
/// count walks every line of every piece (tens of millions), and done at
/// the submission under the lock it stopped every allocation of the title's
/// for seconds (freezes each second, 2026-12-08).
pub(crate) fn line() {
    static BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    if !on() {
        return;
    }
    {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(15)) || BUSY.swap(true, Relaxed) {
            return;
        }
        *last = Some(std::time::Instant::now());
    }
    let Some(copy) = STATE.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
        BUSY.store(false, Relaxed);
        return;
    };
    let made = std::thread::Builder::new().name("victory-pool-allocs".into()).spawn(move || {
        report(&copy);
        BUSY.store(false, Relaxed);
    });
    if made.is_err() {
        BUSY.store(false, Relaxed);
    }
}

fn report(s: &State) {
    struct Held {
        pieces: u64,
        bytes: u64,
        lines: Lines,
        /// Pieces with bookkeeping lines alone, card lines alone, both kinds, none.
        kinds: [u64; 4],
    }
    let mut held: HashMap<u32, Held> = HashMap::new();
    for (&at, piece) in &s.live {
        let l = lines_of(s, at, piece.size);
        let h = held.entry(piece.caller).or_insert(Held { pieces: 0, bytes: 0, lines: Lines::default(), kinds: [0; 4] });
        h.pieces += 1;
        h.bytes += piece.size as u64;
        h.lines.cpu += l.cpu;
        h.lines.card += l.card;
        h.lines.both += l.both;
        h.lines.neither += l.neither;
        h.lines.outside += l.outside;
        let (cpu, card) = (l.cpu + l.both != 0, l.card + l.both != 0);
        h.kinds[match (cpu, card) {
            (true, false) => 0,
            (false, true) => 1,
            (true, true) => 2,
            (false, false) => 3,
        }] += 1;
    }
    let all = held.values().fold([0u64; 4], |mut sum, h| {
        for (a, b) in sum.iter_mut().zip(h.kinds) {
            *a += b;
        }
        sum
    });
    tracing::info!(
        "pool allocs (VICTORY_POOL_ALLOCS): {} pieces handed out and {} taken back since the start ({} of them not known), {} held now by {} callers; held pieces with lines of the title's bookkeeping alone {}, lines the card reads alone {}, both kinds {}, neither {}",
        COUNTS[0].load(Relaxed),
        COUNTS[1].load(Relaxed) + COUNTS[2].load(Relaxed),
        COUNTS[2].load(Relaxed),
        s.live.len(),
        held.len(),
        all[0],
        all[1],
        all[2],
        all[3],
    );
    // The 64 KiB pages by the kinds of piece they hold (kind 1, kind 2 of
    // a watched allocator: [`watched`]), and the bytes of each kind there.
    let mut pages: HashMap<usize, [u64; 2]> = HashMap::new();
    for (&at, piece) in &s.live {
        let kind = usize::from(s.callers[piece.caller as usize].allocator);
        if !(1..=2).contains(&kind) {
            continue;
        }
        let end = at.saturating_add(piece.size);
        let mut page = at & !(PAGE - 1);
        while page < end {
            pages.entry(page).or_default()[kind - 1] += (end.min(page + PAGE) - at.max(page)) as u64;
            page += PAGE;
        }
    }
    if !pages.is_empty() {
        let mut n = [0u64; 3];
        let mut bytes = [[0u64; 2]; 3];
        for held in pages.values() {
            let which = match (held[0] != 0, held[1] != 0) {
                (true, false) => 0,
                (false, true) => 1,
                _ => 2,
            };
            n[which] += 1;
            bytes[which][0] += held[0];
            bytes[which][1] += held[1];
        }
        tracing::info!(
            "pool allocs: 64 KiB pages by the kinds of piece held there: kind 1 alone {} ({:.1} MB), kind 2 alone {} ({:.1} MB), both {} ({:.1} MB of kind 1, {:.1} MB of kind 2)",
            n[0],
            bytes[0][0] as f64 / 1e6,
            n[1],
            bytes[1][1] as f64 / 1e6,
            n[2],
            bytes[2][0] as f64 / 1e6,
            bytes[2][1] as f64 / 1e6,
        );
    }
    let mut top: Vec<(&u32, &Held)> = held.iter().collect();
    top.sort_unstable_by_key(|(_, h)| std::cmp::Reverse(h.bytes));
    for (rank, (caller, h)) in top.into_iter().take(24).enumerate() {
        let asked = &s.callers[*caller as usize];
        let chain: Vec<String> = asked.chain.iter().map(|&at| place(at)).collect();
        tracing::info!(
            "pool allocs rank={} allocator={} held={} held_mb={:.2} asked={} sizes={}..{} pieces_cpu={} pieces_card={} pieces_both={} pieces_neither={} lines_cpu={} lines_card={} lines_both={} lines_neither={} lines_outside={} callers={}",
            rank + 1,
            asked.allocator,
            h.pieces,
            h.bytes as f64 / 1e6,
            asked.count,
            asked.least,
            asked.most,
            h.kinds[0],
            h.kinds[1],
            h.kinds[2],
            h.kinds[3],
            h.lines.cpu,
            h.lines.card,
            h.lines.both,
            h.lines.neither,
            h.lines.outside,
            chain.join(" < "),
        );
    }
}

// ---------------------------------------------------------------------------
// An allocator reached through an object's method table.

/// `VICTORY_POOL_ALLOCS_SPEC=<file>` (with `VICTORY_POOL_ALLOCS=1`): a local
/// file that says how to find an allocator's object among the title image's
/// own data by the values it holds, and which of its methods hand out and
/// take back pieces; those two methods are then watched ([`allocated`],
/// [`freed`]) through a copy of the object's method table. The title's code
/// is not changed, and nothing of it is in this tree: every number comes
/// from the file, which is never part of the repository.
///
/// Lines of `key = value` (numbers decimal or `0x…`; `#` starts a comment):
/// - `image.prefix`: the start of the image's file name.
/// - `find.u32 = <offset>:<value>` (any number of them): a 32-bit field of
///   the record looked for.
/// - `find.pointer = <offset>` (any number): a field that holds a readable
///   address.
/// - `find.object = <offset>`: the field that holds the object: an address
///   in the image's writable data whose first 8 bytes point into the
///   image's data that is neither writable nor code.
/// - `table.slots`: the methods copied; `alloc.slot`, `free.slot`: the two
///   watched; `map.arg`: which argument (the object is 0) is the map of the
///   pieces asked for.
/// - `map.first`, `map.second`: where the map's two counts are (a byte
///   each; the first kind's pieces come first); `map.addr`, `map.size`,
///   `map.step`: a piece's address and size, and the bytes from one piece
///   to the next.
#[cfg(windows)]
mod watched {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering::{Acquire, Release};

    #[derive(Default, Debug)]
    struct Spec {
        prefix: String,
        u32s: Vec<(usize, u32)>,
        pointers: Vec<usize>,
        object: usize,
        slots: usize,
        alloc: usize,
        free: usize,
        map_arg: usize,
        first: usize,
        second: usize,
        addr: usize,
        size: usize,
        step: usize,
    }

    fn number(text: &str) -> Option<usize> {
        let text = text.trim();
        match text.strip_prefix("0x") {
            Some(hex) => usize::from_str_radix(hex, 16).ok(),
            None => text.parse().ok(),
        }
    }

    fn parse(text: &str) -> Option<Spec> {
        let mut spec = Spec::default();
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let (key, value) = (key.trim(), value.trim());
            match key {
                "image.prefix" => spec.prefix = value.to_owned(),
                "find.u32" => {
                    let (at, is) = value.split_once(':')?;
                    spec.u32s.push((number(at)?, number(is)? as u32));
                }
                "find.pointer" => spec.pointers.push(number(value)?),
                "find.object" => spec.object = number(value)?,
                "table.slots" => spec.slots = number(value)?,
                "alloc.slot" => spec.alloc = number(value)?,
                "free.slot" => spec.free = number(value)?,
                "map.arg" => spec.map_arg = number(value)?,
                "map.first" => spec.first = number(value)?,
                "map.second" => spec.second = number(value)?,
                "map.addr" => spec.addr = number(value)?,
                "map.size" => spec.size = number(value)?,
                "map.step" => spec.step = number(value)?,
                _ => return None,
            }
        }
        let fits = !spec.prefix.is_empty()
            && !spec.u32s.is_empty()
            && spec.slots <= 1024
            && spec.alloc < spec.slots
            && spec.free < spec.slots
            && (1..4).contains(&spec.map_arg)
            && spec.step != 0;
        fits.then_some(spec)
    }

    static SPEC: OnceLock<Option<Spec>> = OnceLock::new();
    fn spec() -> Option<&'static Spec> {
        SPEC.get_or_init(|| {
            let file = std::env::var_os("VICTORY_POOL_ALLOCS_SPEC")?;
            let spec = std::fs::read_to_string(&file).ok().and_then(|text| parse(&text));
            if spec.is_none() {
                tracing::warn!("VICTORY_POOL_ALLOCS_SPEC: the file could not be read as a description; nothing is watched");
            }
            spec
        })
        .as_ref()
    }

    /// The image whose file name starts with `prefix`: its base, and its
    /// sections as (start, end, writable, code).
    fn image(prefix: &str) -> Option<(usize, Vec<(usize, usize, bool, bool)>)> {
        use windows_sys::Win32::System::ProcessStatus::{K32EnumProcessModules, K32GetModuleBaseNameW};
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let mut modules = vec![std::ptr::null_mut(); 2048];
        let mut bytes = 0u32;
        // SAFETY: fills our own array with at most its size in bytes.
        if unsafe { K32EnumProcessModules(GetCurrentProcess(), modules.as_mut_ptr(), (modules.len() * size_of::<usize>()) as u32, &mut bytes) } == 0 {
            return None;
        }
        modules.truncate(bytes as usize / size_of::<usize>());
        for module in modules {
            let mut name = [0u16; 260];
            // SAFETY: fills our own buffer with at most its length.
            let n = unsafe { K32GetModuleBaseNameW(GetCurrentProcess(), module, name.as_mut_ptr(), name.len() as u32) } as usize;
            if !String::from_utf16_lossy(&name[..n.min(name.len())]).starts_with(prefix) {
                continue;
            }
            let base = module as usize;
            let mut head = vec![0u8; 4096];
            let got = super::super::hooks::read(base, &mut head);
            let head = &head[..got];
            let u32_at = |at: usize| head.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize);
            let u16_at = |at: usize| head.get(at..at + 2).map(|b| u16::from_le_bytes(b.try_into().unwrap()) as usize);
            let pe = u32_at(0x3c)?;
            let (count, optional) = (u16_at(pe + 6)?, u16_at(pe + 20)?);
            let table = pe + 24 + optional;
            let mut sections = Vec::new();
            for i in 0..count {
                let at = table + i * 40;
                let (size, rva, flags) = (u32_at(at + 8)?, u32_at(at + 12)?, u32_at(at + 36)?);
                sections.push((base + rva, base + rva + size, flags & 0x8000_0000 != 0, flags & 0x2000_0020 != 0));
            }
            return Some((base, sections));
        }
        None
    }

    fn qword(at: usize) -> Option<usize> {
        let mut b = [0u8; 8];
        (super::super::hooks::read(at, &mut b) == 8).then(|| usize::from_le_bytes(b))
    }

    /// The object the description names, found among the image's writable
    /// data: `None` if no place or more than one fits.
    fn find(spec: &Spec) -> Option<usize> {
        let (_, sections) = image(&spec.prefix)?;
        let within = |at: usize, writable: bool| sections.iter().any(|&(lo, hi, w, code)| (lo..hi).contains(&at) && w == writable && (writable || !code));
        let span = spec.u32s.iter().map(|&(at, _)| at + 4).chain(spec.pointers.iter().map(|&at| at + 8)).chain([spec.object + 8]).max()?;
        let mut found = Vec::new();
        for &(lo, hi, writable, _) in &sections {
            if !writable || hi - lo < span {
                continue;
            }
            let mut data = vec![0u8; hi - lo];
            let mut got = 0;
            while got < data.len() {
                let n = (1 << 20).min(data.len() - got);
                if super::super::hooks::read(lo + got, &mut data[got..got + n]) != n {
                    break;
                }
                got += n;
            }
            let data = &data[..got];
            let mut at = 0;
            while at + span <= data.len() {
                let u32_is = |&(off, is): &(usize, u32)| u32::from_le_bytes(data[at + off..at + off + 4].try_into().unwrap()) == is;
                let ptr = |off: usize| usize::from_le_bytes(data[at + off..at + off + 8].try_into().unwrap());
                if spec.u32s.iter().all(u32_is) && spec.pointers.iter().all(|&off| qword(ptr(off)).is_some()) {
                    let object = ptr(spec.object);
                    if within(object, true) && qword(object).is_some_and(|table| within(table, false)) {
                        found.push(object);
                    }
                }
                at += 8;
            }
        }
        found.dedup();
        match found[..] {
            [object] => Some(object),
            _ => {
                tracing::info!("pool allocs: {} places of the image fit the description (one is needed)", found.len());
                None
            }
        }
    }

    static ALLOC: AtomicUsize = AtomicUsize::new(0);
    static FREE: AtomicUsize = AtomicUsize::new(0);

    /// The map's pieces: (kind, address, size).
    fn pieces(spec: &Spec, map: usize) -> Vec<(u8, usize, usize)> {
        let mut head = [0u8; 16];
        if map == 0 || super::super::hooks::read(map, &mut head) != head.len() || spec.first.max(spec.second) >= head.len() {
            return Vec::new();
        }
        let (first, second) = (usize::from(head[spec.first]), usize::from(head[spec.second]));
        (0..first + second)
            .filter_map(|i| {
                let at = qword(map + spec.addr + spec.step * i)?;
                let size = qword(map + spec.size + spec.step * i)?;
                Some((if i < first { 1 } else { 2 }, at, size))
            })
            .collect()
    }

    fn chain() -> [usize; DEEP] {
        use windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace;
        // (Past this function, the method and the title's own two wrappers of it.)
        let mut frames = [std::ptr::null_mut(); DEEP + 2];
        // SAFETY: fills our own array with at most its length.
        let n = usize::from(unsafe { RtlCaptureStackBackTrace(2, frames.len() as u32, frames.as_mut_ptr(), std::ptr::null_mut()) });
        std::array::from_fn(|i| if i + 2 < n { frames[i + 2] as usize } else { 0 })
    }

    type Method = unsafe extern "system" fn(usize, usize, usize, usize) -> usize;

    unsafe extern "system" fn alloc(a: usize, b: usize, c: usize, d: usize) -> usize {
        // SAFETY: the object's own method, with the arguments it was given.
        let original: Method = unsafe { std::mem::transmute(ALLOC.load(Acquire)) };
        let out = unsafe { original(a, b, c, d) };
        if out & 0xff != 0
            && let Some(spec) = spec()
        {
            let who = chain();
            for (kind, at, size) in pieces(spec, [a, b, c, d][spec.map_arg]) {
                allocated(kind, at, size, who);
            }
        }
        out
    }

    unsafe extern "system" fn free(a: usize, b: usize, c: usize, d: usize) -> usize {
        if let Some(spec) = spec() {
            for (_, at, _) in pieces(spec, [a, b, c, d][spec.map_arg]) {
                freed(at);
            }
        }
        // SAFETY: as in `alloc`.
        let original: Method = unsafe { std::mem::transmute(FREE.load(Acquire)) };
        unsafe { original(a, b, c, d) }
    }

    /// Looks for the object until it is found (once a second, for two
    /// minutes), then watches its two methods. Called at submissions.
    pub(super) fn tick() {
        static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        static NEXT: AtomicU64 = AtomicU64::new(0);
        static TRIES: AtomicU64 = AtomicU64::new(0);
        static BEGAN: OnceLock<std::time::Instant> = OnceLock::new();
        if DONE.load(Relaxed) {
            return;
        }
        let now = BEGAN.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64;
        if now < NEXT.load(Relaxed) {
            return;
        }
        NEXT.store(now + 1000, Relaxed);
        let Some(spec) = spec() else {
            DONE.store(true, Relaxed);
            return;
        };
        let Some(object) = find(spec) else {
            if TRIES.fetch_add(1, Relaxed) >= 120 {
                DONE.store(true, Relaxed);
                tracing::warn!("pool allocs: the allocator's object was not found; nothing is watched");
            }
            return;
        };
        DONE.store(true, Relaxed);
        let Some(table) = qword(object) else {
            return;
        };
        let mut copy = vec![0usize; spec.slots];
        for (i, slot) in copy.iter_mut().enumerate() {
            let Some(method) = qword(table + i * 8) else {
                tracing::warn!("pool allocs: the object's method table could not be read; nothing is watched");
                return;
            };
            *slot = method;
        }
        ALLOC.store(copy[spec.alloc], Release);
        FREE.store(copy[spec.free], Release);
        copy[spec.alloc] = alloc as *const () as usize;
        copy[spec.free] = free as *const () as usize;
        let copy = Box::leak(copy.into_boxed_slice());
        // SAFETY: the object's first field, a pointer, in the image's
        // writable data: one aligned store; our copy holds every method the
        // object had, and lives for good.
        unsafe { (*(object as *const AtomicUsize)).store(copy.as_ptr() as usize, Release) };
        tracing::info!("pool allocs: the allocator's object is found and its two methods are watched (VICTORY_POOL_ALLOCS_SPEC)");
    }

    #[cfg(test)]
    pub(super) fn parsed(text: &str) -> Option<(usize, usize, usize)> {
        parse(text).map(|s| (s.alloc, s.free, s.u32s.len()))
    }
}

/// At a submission: the allocator's object looked for, until found.
pub(crate) fn tick() {
    #[cfg(windows)]
    if on() {
        watched::tick();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn a_description_is_read() {
        let text = "image.prefix = some\nfind.u32 = 0x8:7 # a count\nfind.object = 0x10\ntable.slots = 16\nalloc.slot = 3\nfree.slot = 4\nmap.arg = 2\nmap.addr = 8\nmap.size = 16\nmap.step = 24\n";
        assert_eq!(watched::parsed(text), Some((3, 4, 1)));
        assert_eq!(watched::parsed("alloc.slot = 3\n"), None);
        assert_eq!(watched::parsed(&text.replace("free.slot = 4", "free.slot = 40")), None);
    }

    #[test]
    fn pieces_are_kept_by_their_callers() {
        let (a, b) = ([0x1000, 0x2000, 0], [0x1000, 0x3000, 0]);
        allocated(7, 0x10_0000, 256, a);
        allocated(7, 0x10_0100, 64, a);
        allocated(7, 0x20_0000, 4096, b);
        freed(0x10_0100);
        freed(0x55_0000);
        with(|s| {
            assert_eq!(s.live.len(), 2);
            let first = &s.callers[s.live[&0x10_0000].caller as usize];
            assert_eq!((first.count, first.bytes, first.least, first.most), (2, 320, 64, 256));
            assert_ne!(s.live[&0x10_0000].caller, s.live[&0x20_0000].caller);
        });
        assert_eq!(COUNTS[2].load(Relaxed), 1);
    }
}
