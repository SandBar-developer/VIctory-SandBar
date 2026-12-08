//! Keeps the title's small CPU-only pieces off the 64 KiB pages its card
//! reads (`VICTORY_ARENA_SMALL_APART=1`, off unless set, which `victory play` does; `=keep` leaves the
//! release of an emptied page as the title has it).
//!
//! In `game_scarlett_master.exe` 1.0.2.1 the arena's small pieces (up to
//! 60 KiB) are runs of 4 KiB blocks inside shared 64 KiB pages. A piece is
//! asked for the CPU alone or for the CPU and the card, but every such page
//! is committed for both, and a CPU-only piece takes the first page with
//! room. So the title's bookkeeping (counters, links, flags: stored many
//! times a frame) shares pages with data the card reads, and each such
//! store must be carried to the card's copy of the page. With this switch:
//!
//! - where the allocate routine calls its page finder, the kind asked for
//!   is kept (the arena's lock is held);
//! - where the finder reads the head of one of its 16 lists for a CPU-only
//!   piece, a list whose head page is registered with the card is shown as
//!   empty (the finder is handed a record of our own whose heads all say
//!   so; nothing of the title's is written), so the piece goes to a page
//!   the card does not have, or to a new one;
//! - where a new page's commit is queued for a CPU-only piece, it is
//!   committed for the CPU alone;
//! - where an emptied page's release is queued, one the card does not have
//!   is released for the CPU alone.
//!
//! Pieces for the card are placed as before: the title's own search already
//! takes only pages registered with the card for them. Without the title's
//! second (linear) view every commit registers with the card, and nothing
//! is changed.
//!
//! Each place is checked first as `heapclass` checks its own: offset,
//! length and BLAKE3-64 of the routine. If one differs, nothing is hooked.

use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};

use victory_loader::callhook::{self, Regs};
use victory_loader::heap_sites::Site;

/// A routine of the title's: offset, length, BLAKE3-64.
struct Window {
    name: &'static str,
    at: usize,
    len: usize,
    digest: u64,
}

const ALLOCATE: Window = Window { name: "arena small allocation", at: 0x523_84c0, len: 0xc7, digest: 0xe974_211a_7542_8d1c };
const FIND: Window = Window { name: "arena small page finder", at: 0x523_8590, len: 0x1ef, digest: 0xd1db_17e0_3e96_97ba };
const RELEASE: Window = Window { name: "arena small release", at: 0x4f8_ef80, len: 0xb3, digest: 0xa732_c8be_e801_748b };
const WINDOWS: [&Window; 3] = [&ALLOCATE, &FIND, &RELEASE];

/// The allocate routine's call of the finder: rcx the run wanted in 4 KiB
/// blocks, dl the kind (0: the CPU alone).
const CALLS_FIND: usize = ALLOCATE.at + 0x22;
/// Its call that queues a new page's commit: rdx the operation (0: both),
/// r8 the page's address.
const CALLS_COMMIT: usize = ALLOCATE.at + 0xb9;
/// The finder's read of a list's head for a CPU-only piece (5 bytes, one
/// instruction, entered only at its start): rdx the record, r8 the list.
const READS_HEAD: usize = FIND.at + 0x35;
const READS_HEAD_MOVED: usize = 5;
/// The release routine's call that queues an emptied page's decommit: rdx
/// the operation (3: both), r8 the page's address.
const CALLS_DECOMMIT: usize = RELEASE.at + 0x8d;
/// The routine that queues a page command.
const QUEUE: usize = 0x00f_7c20;

/// The arena's first view's base (8 bytes), in the title's data.
const VIEW: usize = 0x9e1_dac0;
/// The pages' record: the table's address at +0 (8 bytes a page), the
/// number of pages at +0x10 (u32), the 16 lists' heads at +0x74 (u32 each).
const RECORD: usize = 0x71b_fb08;
const RECORD_PAGES: usize = 0x10;
const RECORD_HEADS: usize = 0x74;
const LISTS: usize = 16;
/// The linear view's base (8 bytes); zero: there is none.
const LINEAR: usize = 0x71b_faa8;

/// A head that names no page.
const NO_PAGE: u32 = 0x1f_ffff;
/// A page's entry: registered with the card.
const ON_CARD: u64 = 1 << 63;
const PAGE: u64 = 0x1_0000;

/// Page commands.
const COMMIT_CPU: u64 = 1;
const DECOMMIT_BOTH: u64 = 3;
const DECOMMIT_CPU: u64 = 4;

/// Our stand-in for the record, its heads all [`NO_PAGE`].
const STAND_IN: usize = 0x400;

static BASE: AtomicUsize = AtomicUsize::new(0);
static OURS: AtomicUsize = AtomicUsize::new(0);
/// The kind the allocation in hand asked for (under the arena's lock).
static KIND: AtomicU8 = AtomicU8::new(NOT_ASKED);
const NOT_ASKED: u8 = 0xff;

static ASKED_CPU: AtomicU64 = AtomicU64::new(0);
static ASKED_CARD: AtomicU64 = AtomicU64::new(0);
static HIDDEN: AtomicU64 = AtomicU64::new(0);
static SHOWN: AtomicU64 = AtomicU64::new(0);
static COMMITTED_CPU: AtomicU64 = AtomicU64::new(0);
static COMMITTED_BOTH: AtomicU64 = AtomicU64::new(0);
static RELEASED_CPU: AtomicU64 = AtomicU64::new(0);
static RELEASED_BOTH: AtomicU64 = AtomicU64::new(0);
/// Things not as recorded: a record address that is neither the title's
/// nor ours, a head past the table, a store into our stand-in.
static ODD: AtomicU64 = AtomicU64::new(0);

/// What the switch asks for: nothing, everything, or everything but the
/// release.
fn asked() -> Option<bool> {
    match std::env::var("VICTORY_ARENA_SMALL_APART").ok()?.trim() {
        "" | "0" => None,
        "keep" => Some(false),
        _ => Some(true),
    }
}

/// Installs the hooks if `VICTORY_ARENA_SMALL_APART` asks for them.
///
/// # Safety
/// `base` is the mapped title image of `size` bytes, and no title thread
/// runs yet.
pub unsafe fn install(base: usize, size: usize) {
    let Some(release) = asked() else {
        return;
    };
    // SAFETY: the caller's mapped image.
    let image = unsafe { std::slice::from_raw_parts(base as *const u8, size) };
    for window in WINDOWS {
        if let Err(why) = check(image, window) {
            tracing::warn!(place = window.name, at = format_args!("{:#x}", window.at), why, "arena small pieces: the title's code is not as recorded; nothing is changed");
            return;
        }
    }
    if RECORD + STAND_IN > size || VIEW + 8 > size || LINEAR + 8 > size {
        tracing::warn!("arena small pieces: the title's data is not where recorded; nothing is changed");
        return;
    }
    let calls = [(CALLS_FIND, FIND.at), (CALLS_COMMIT, QUEUE), (CALLS_DECOMMIT, QUEUE)];
    for (site, target) in calls {
        if !callhook::is_call_to(&image[site..site + 5], base + site, base + target) {
            tracing::warn!(at = format_args!("{site:#x}"), "arena small pieces: a call is not as recorded; nothing is changed");
            return;
        }
    }
    let ours = Box::leak(vec![0u32; STAND_IN / 4].into_boxed_slice());
    OURS.store(ours.as_mut_ptr() as usize, Ordering::Relaxed);
    BASE.store(base, Ordering::Relaxed);
    // The page choice last: until it is made, pages are committed as the
    // title has it, which every piece may take.
    let mut made = Ok(());
    if release {
        // SAFETY: checked above; no title thread runs yet.
        made = unsafe { callhook::redirect_call(base + CALLS_DECOMMIT, base + QUEUE, decommitting) };
    }
    // SAFETY: as above.
    let made = made
        .and_then(|()| unsafe { callhook::redirect_call(base + CALLS_FIND, base + FIND.at, asking) })
        .and_then(|()| unsafe { callhook::redirect_call(base + CALLS_COMMIT, base + QUEUE, committing) })
        .and_then(|()| {
            let moved = &image[READS_HEAD..READS_HEAD + READS_HEAD_MOVED];
            // SAFETY: as above; one whole instruction, position
            // independent, entered only at its start.
            unsafe { callhook::hook_entry(base + READS_HEAD, moved, reading_head) }
        });
    if let Err(e) = made {
        tracing::warn!(error = %e, "arena small pieces: a hook could not be made; those before it stay and change nothing a piece cannot live with");
        return;
    }
    tracing::info!(release, "arena small pieces: CPU-only pieces are kept off the pages the card reads (VICTORY_ARENA_SMALL_APART)");
    let _ = std::thread::Builder::new().name("victory-small-apart".into()).spawn(|| loop {
        std::thread::sleep(std::time::Duration::from_secs(15));
        let n = |c: &AtomicU64| c.load(Ordering::Relaxed);
        tracing::info!(
            "arena small pieces (VICTORY_ARENA_SMALL_APART): asked for the CPU alone {} and for the card {}; lists with a card page at their head shown empty {}, shown as they are {}; new pages committed for the CPU alone {}, for both {}; emptied pages released for the CPU alone {}, for both {}; not as recorded {}",
            n(&ASKED_CPU),
            n(&ASKED_CARD),
            n(&HIDDEN),
            n(&SHOWN),
            n(&COMMITTED_CPU),
            n(&COMMITTED_BOTH),
            n(&RELEASED_CPU),
            n(&RELEASED_BOTH),
            n(&ODD)
        );
    });
}

/// Whether `image` holds `window` as recorded.
fn check(image: &[u8], window: &Window) -> Result<(), &'static str> {
    let Some(bytes) = image.get(window.at..window.at + window.len) else {
        return Err("outside the image");
    };
    if Site::tag(bytes) != window.digest {
        return Err("its bytes hash otherwise");
    }
    Ok(())
}

/// Whether the title has its linear view (without it every page is
/// registered with the card, whatever is asked).
///
/// # Safety
/// `base` is the mapped title image.
unsafe fn linear(base: usize) -> bool {
    // SAFETY: the title's data, checked to lie in the image.
    unsafe { ((base + LINEAR) as *const u64).read_unaligned() != 0 }
}

/// The entry of the page at `address`, if the table has it.
///
/// # Safety
/// `base` is the mapped title image; the arena's lock is held.
unsafe fn entry_at(base: usize, address: u64) -> Option<u64> {
    // SAFETY: the title's data, checked to lie in the image.
    let view = unsafe { ((base + VIEW) as *const u64).read_unaligned() };
    let index = address.checked_sub(view)? / PAGE;
    // SAFETY: as `entry`'s.
    unsafe { entry(base + RECORD, index) }
}

/// The entry of page `index` in the record at `record`.
///
/// # Safety
/// `record` is the title's pages' record; the arena's lock is held.
unsafe fn entry(record: usize, index: u64) -> Option<u64> {
    // SAFETY: the caller's record.
    let (table, pages) = unsafe { ((record as *const u64).read_unaligned(), ((record + RECORD_PAGES) as *const u32).read_unaligned()) };
    if table == 0 || index >= u64::from(pages) {
        return None;
    }
    // SAFETY: inside the title's table.
    Some(unsafe { ((table + 8 * index) as *const u64).read_unaligned() })
}

unsafe extern "C" fn asking(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved volatile registers.
    let regs = unsafe { &*regs };
    let kind = (regs.rdx & 0xff) as u8;
    KIND.store(kind.min(1), Ordering::Relaxed);
    if kind == 0 { &ASKED_CPU } else { &ASKED_CARD }.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "C" fn committing(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved volatile registers.
    let regs = unsafe { &mut *regs };
    let base = BASE.load(Ordering::Relaxed);
    // SAFETY: the mapped title image.
    if KIND.swap(NOT_ASKED, Ordering::Relaxed) == 0 && regs.rdx == 0 && unsafe { linear(base) } {
        regs.rdx = COMMIT_CPU;
        COMMITTED_CPU.fetch_add(1, Ordering::Relaxed);
    } else {
        COMMITTED_BOTH.fetch_add(1, Ordering::Relaxed);
    }
}

unsafe extern "C" fn decommitting(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved volatile registers.
    let regs = unsafe { &mut *regs };
    let base = BASE.load(Ordering::Relaxed);
    // SAFETY: the mapped title image; the release holds the arena's lock.
    let cpu_alone = regs.rdx == DECOMMIT_BOTH && unsafe { linear(base) && entry_at(base, regs.r8).is_some_and(|e| e & ON_CARD == 0) };
    if cpu_alone {
        regs.rdx = DECOMMIT_CPU;
        RELEASED_CPU.fetch_add(1, Ordering::Relaxed);
    } else {
        RELEASED_BOTH.fetch_add(1, Ordering::Relaxed);
    }
}

unsafe extern "C" fn reading_head(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved volatile registers.
    let regs = unsafe { &mut *regs };
    let base = BASE.load(Ordering::Relaxed);
    let real = base + RECORD;
    let ours = OURS.load(Ordering::Relaxed);
    if regs.rdx != real as u64 && regs.rdx != ours as u64 {
        ODD.fetch_add(1, Ordering::Relaxed);
        return;
    }
    // SAFETY: the title's record and our stand-in; the finder holds the
    // arena's lock.
    let hide = unsafe { linear(base) && hides(real, regs.r8) };
    if !hide {
        regs.rdx = real as u64;
        SHOWN.fetch_add(1, Ordering::Relaxed);
        return;
    }
    // SAFETY: as above; both are `STAND_IN` bytes, and only this thread is
    // in the finder.
    unsafe {
        let heads = (ours + RECORD_HEADS) as *mut u32;
        if (0..LISTS).any(|i| heads.add(i).read_unaligned() != NO_PAGE) && ((ours + RECORD_PAGES) as *const u32).read_unaligned() != 0 {
            ODD.fetch_add(1, Ordering::Relaxed);
        }
        std::ptr::copy_nonoverlapping(real as *const u8, ours as *mut u8, STAND_IN);
        for i in 0..LISTS {
            heads.add(i).write_unaligned(NO_PAGE);
        }
    }
    regs.rdx = ours as u64;
    HIDDEN.fetch_add(1, Ordering::Relaxed);
}

/// Whether list `list` of the record at `record` has a page registered
/// with the card at its head.
///
/// # Safety
/// `record` is the title's pages' record; the arena's lock is held.
unsafe fn hides(record: usize, list: u64) -> bool {
    if list >= LISTS as u64 {
        return false;
    }
    // SAFETY: the caller's record.
    let head = unsafe { ((record + RECORD_HEADS + 4 * list as usize) as *const u32).read_unaligned() };
    if head == NO_PAGE {
        return false;
    }
    // SAFETY: as above.
    match unsafe { entry(record, u64::from(head)) } {
        Some(e) => e & ON_CARD != 0,
        None => {
            ODD.fetch_add(1, Ordering::Relaxed);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hooks_lie_inside_their_routines() {
        assert!(CALLS_FIND + 5 <= ALLOCATE.at + ALLOCATE.len && CALLS_COMMIT + 5 <= ALLOCATE.at + ALLOCATE.len);
        assert!(READS_HEAD + READS_HEAD_MOVED <= FIND.at + FIND.len);
        assert!(CALLS_DECOMMIT + 5 <= RELEASE.at + RELEASE.len);
        assert!(RECORD_HEADS + 4 * LISTS <= STAND_IN);
    }

    #[test]
    fn a_list_headed_by_a_card_page_is_hidden() {
        let table = [0u64, ON_CARD | 5, 7];
        let mut record = vec![0u32; STAND_IN / 4];
        let at = record.as_mut_ptr() as usize;
        // SAFETY: a record of our own.
        unsafe {
            (at as *mut u64).write_unaligned(table.as_ptr() as u64);
            ((at + RECORD_PAGES) as *mut u32).write_unaligned(3);
            for i in 0..LISTS {
                ((at + RECORD_HEADS + 4 * i) as *mut u32).write_unaligned(NO_PAGE);
            }
            ((at + RECORD_HEADS) as *mut u32).write_unaligned(1);
            ((at + RECORD_HEADS + 4) as *mut u32).write_unaligned(2);
            ((at + RECORD_HEADS + 8) as *mut u32).write_unaligned(9);
            assert!(hides(at, 0));
            assert!(!hides(at, 1));
            // Past the table: left as it is.
            assert!(!hides(at, 2));
            assert!(!hides(at, 3));
            assert!(!hides(at, 16));
            assert_eq!(entry(at, 1), Some(ON_CARD | 5));
            assert_eq!(entry(at, 3), None);
        }
    }

    /// With `VICTORY_GAME_DIR` naming a dump of 1.0.2.1: the recorded
    /// routines are what its image holds.
    #[test]
    fn the_title_holds_the_places() {
        let Some(dir) = std::env::var_os("VICTORY_GAME_DIR") else {
            return;
        };
        let path = std::path::Path::new(&dir).join("game_scarlett_master.exe");
        let Ok(file) = std::fs::read(&path) else {
            return;
        };
        let info = victory_pe::ImageInfo::parse(&file).expect("a PE image");
        let mut differ = Vec::new();
        for window in WINDOWS {
            let at = info.rva_to_file_offset(window.at as u32).expect("in a section") as usize;
            let tag = Site::tag(&file[at..at + window.len]);
            eprintln!("{}: {:#x}+{:#x} digest {tag:#018x}", window.name, window.at, window.len);
            if tag != window.digest {
                differ.push(window.name);
            }
        }
        assert!(differ.is_empty(), "{differ:?}");
    }
}
