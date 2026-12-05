use super::*;
use crate::shadow::onepass::{self as one, CopyOut, Mode};
use std::sync::atomic::AtomicU64;

static WINDOW: Mutex<Option<(Memory, Option<Vec<u8>>)>> = Mutex::new(None);

static MIRROR_SPARE: Mutex<Vec<u8>> = Mutex::new(Vec::new());

static SIZES: Mutex<([u64; 8], usize)> = Mutex::new(([0; 8], 0));

static ONE: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
static SAID_AT: AtomicU64 = AtomicU64::new(u64::MAX);

const EVERY: u64 = 600;
/// Cap the speculative 1-pass upload window so a single huge world-load
/// submission (e.g. hundreds of MiB) cannot poison `SIZES` into allocating
/// gigabyte-scale D3D12 upload heaps and exhausting shared GPU memory.
const MAX_WINDOW: u64 = 64 << 20;

fn window_size(sizes: &[u64]) -> Option<u64> {
    let most = sizes.iter().copied().max().unwrap_or(0);
    (most > 0).then(|| (most + most / 4 + (4 << 20)).min(MAX_WINDOW))
}

fn old_used<'a>(dirty: impl Iterator<Item = &'a [(usize, usize)]>) -> u64 {
    let mut at = 0u64;
    for ranges in dirty {
        let mut words = 0u64;
        for &(a, b) in ranges {
            if short(a, b - a) {
                words += ((b - a) / 4) as u64;
            } else {
                at += ((b - a) as u64).next_multiple_of(16);
            }
        }
        at += (words * 8).next_multiple_of(16);
    }
    at
}

pub(super) fn open(host: &Host) {
    let mode = one::mode();
    if mode == Mode::Off || !own() || one::is_open() || !crate::shadow::cards() {
        return;
    }
    let size = {
        let sizes = SIZES.lock().unwrap_or_else(|e| e.into_inner());
        window_size(&sizes.0)
    };
    let Some(size) = size else {
        return;
    };
    let Some(memory) = memory(host, size) else {
        return;
    };
    let cap = memory.size as usize;
    let mut mirror = (mode == Mode::Check).then(|| {
        let mut spare =
            std::mem::take(&mut *MIRROR_SPARE.lock().unwrap_or_else(|e| e.into_inner()));
        spare.clear();
        spare.resize(cap, 0);
        spare
    });
    let mirror_at = mirror.as_mut().map_or(0, |m| m.as_mut_ptr() as usize);
    unsafe { one::open(memory.data, cap, mirror_at) };
    *WINDOW.lock().unwrap_or_else(|e| e.into_inner()) = Some((memory, mirror));
}

fn spare_mirror(mirror: Option<Vec<u8>>) {
    if let Some(mirror) = mirror {
        *MIRROR_SPARE.lock().unwrap_or_else(|e| e.into_inner()) = mirror;
    }
}

pub(super) fn take(
    host: &Host,
    dirty: &[(std::sync::Arc<Shadow>, crate::shadow::DirtyRanges)],
    mode: Mode,
) -> Option<Own> {
    let began = std::time::Instant::now();
    let closed = one::close();
    let window = WINDOW.lock().unwrap_or_else(|e| e.into_inner()).take();
    let used_before = old_used(dirty.iter().map(|(_, r)| r.as_slice()));
    {
        let mut sizes = SIZES.lock().unwrap_or_else(|e| e.into_inner());
        let at = sizes.1 % sizes.0.len();
        sizes.0[at] = used_before;
        sizes.1 += 1;
    }
    ONE[2].fetch_add(1, Ordering::Relaxed);
    let sent_bytes: u64 = dirty
        .iter()
        .flat_map(|(_, r)| r.iter())
        .map(|&(a, b)| (b - a) as u64)
        .sum();
    let as_before = |why: usize| {
        ONE[why].fetch_add(1, Ordering::Relaxed);
        ONE[1].fetch_add(sent_bytes, Ordering::Relaxed);
        say();
        take_two(host, dirty)
    };
    let (Some(closed), Some((memory, mirror))) = (closed, window) else {
        return as_before(3);
    };
    let outs: Vec<CopyOut> = dirty
        .iter()
        .map(|(shadow, ranges)| one::plan_copy(ranges, shadow.onepass_drain(closed.number)))
        .collect();
    if used_before == 0 || pass(host).is_none() {
        give_back(memory);
        spare_mirror(mirror);
        return if used_before == 0 { None } else { as_before(3) };
    }
    let mut plan = PlanBuffers::take();
    let mut tail = (closed.top as u64).next_multiple_of(16);
    let mut moves: Vec<(usize, usize, usize)> = Vec::new();
    let mut scatter: Vec<(usize, u64)> = Vec::new();
    let (mut one_pass, mut fresh) = (0u64, 0u64);
    for (i, ((shadow, _), out)) in dirty.iter().zip(&outs).enumerate() {
        let runs_start = plan.runs.len();
        let from = shadow.card_data() as usize;
        for &(off, src, len) in &out.runs {
            match src {
                Some(mem) => plan.runs.push((off, mem as u64, len)),
                None => {
                    plan.runs.push((off, tail, len));
                    moves.push((from + off, tail as usize, len));
                    tail += (len as u64).next_multiple_of(16);
                }
            }
        }
        let words: usize = out.fresh_pairs.iter().map(|r| (r.1 - r.0) / 4).sum();
        let pairs = (tail, words as u32);
        if words > 0 {
            scatter.push((i, tail));
        }
        tail += (words as u64 * 8).next_multiple_of(16);
        let extra = (plan.extra.len() as u32, out.rec_pairs.len() as u32);
        plan.extra
            .extend(out.rec_pairs.iter().map(|&(mem, n)| (mem as u64, n)));
        plan.copies.push(Copy {
            runs_start,
            runs_len: plan.runs.len() - runs_start,
            pairs,
            extra,
        });
        one_pass += out.one_pass;
        fresh += out.fresh;
    }
    if tail > memory.size {
        give_back(memory);
        spare_mirror(mirror);
        return as_before(4);
    }
    let (data, mirror_at) = (
        memory.data,
        mirror.as_ref().map_or(0, |m| m.as_ptr() as usize),
    );
    let put = |from: usize, to: usize, len: usize| {
        unsafe {
            std::ptr::copy_nonoverlapping(from as *const u8, (data + to) as *mut u8, len);
            if mirror_at != 0 {
                std::ptr::copy_nonoverlapping(from as *const u8, (mirror_at + to) as *mut u8, len);
            }
        }
    };
    let scatter_one = |k: usize| {
        let (i, at) = scatter[k];
        let from = dirty[i].0.card_data() as usize;
        let mut to = at as usize;
        for &(a, b) in &outs[i].fresh_pairs {
            for offset in (a..b).step_by(4) {
                unsafe {
                    let word = ((from + offset) as *const u32).read_unaligned();
                    ((data + to) as *mut [u32; 2]).write_unaligned([offset as u32, word]);
                    if mirror_at != 0 {
                        ((mirror_at + to) as *mut [u32; 2]).write_unaligned([offset as u32, word]);
                    }
                }
                to += 8;
            }
        }
    };
    let total: u64 = moves.iter().map(|m| m.2 as u64).sum();
    if parallel_copy_work(false, moves.len(), total, scatter.len() > 1) {
        let (mut pieces, mut tasks) = (Vec::new(), Vec::new());
        pack_copy_tasks_into(&moves, &mut pieces, &mut tasks);
        let n_scatter = scatter.len();
        let job = |k: usize| {
            if k < n_scatter {
                scatter_one(k);
            } else {
                let (lo, hi) = tasks[k - n_scatter];
                for &(from, to, len) in &pieces[lo..hi] {
                    put(from, to, len);
                }
            }
        };
        let jobs = n_scatter + tasks.len();
        if jobs > 1 {
            crate::land::each_under(jobs, &job);
        } else if jobs == 1 {
            job(0);
        }
    } else {
        (0..scatter.len()).for_each(scatter_one);
        for &(from, to, len) in &moves {
            put(from, to, len);
        }
    }
    ONE[0].fetch_add(one_pass, Ordering::Relaxed);
    ONE[1].fetch_add(fresh, Ordering::Relaxed);
    STATS[0].fetch_add(total, Ordering::Relaxed);
    STATS[1].fetch_add(moves.len() as u64, Ordering::Relaxed);
    STATS[2].fetch_add(
        outs.iter()
            .flat_map(|o| &o.fresh_pairs)
            .map(|r| ((r.1 - r.0) / 4) as u64)
            .sum(),
        Ordering::Relaxed,
    );
    STATS[3].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
    if mode == Mode::Check
        && let Some(mirror) = &mirror
    {
        let mut compared = 0u64;
        let mut differ = 0u64;
        for ((shadow, ranges), copy) in dirty.iter().zip(&plan.copies) {
            let cpu = shadow.card_data();
            let held =
                |a: usize, b: usize| unsafe { std::slice::from_raw_parts(cpu.add(a), b - a) };
            let found = check(
                ranges,
                held,
                copy,
                &plan,
                mirror,
                &mut |offset, want, got| {
                    let (start, _) = shadow.span();
                    tracing::warn!(
                        copy = format_args!("{start:#x}"),
                        offset = format_args!("{offset:#x}"),
                        address = format_args!("{:#x}", start as usize + offset),
                        want,
                        got,
                        "VICTORY_SEND_ONEPASS=check: the one pass sends other bytes than the two"
                    );
                },
            );
            compared += found.0;
            differ += found.1;
        }
        ONE[5].fetch_add(compared, Ordering::Relaxed);
        ONE[6].fetch_add(differ, Ordering::Relaxed);
    }
    spare_mirror(mirror);
    say();
    Some(Own {
        memory,
        plan,
        used: tail,
        copying: std::sync::Mutex::new(None),
    })
}

fn check<'a>(
    ranges: &[(usize, usize)],
    held: impl Fn(usize, usize) -> &'a [u8],
    copy: &Copy,
    plan: &PlanBuffers,
    mirror: &[u8],
    say: &mut dyn FnMut(usize, String, String),
) -> (u64, u64) {
    let mut before = PlanBuffers {
        copies: Vec::new(),
        runs: Vec::new(),
        extra: Vec::new(),
    };
    let summary = plan_dirty_ranges(std::iter::once(ranges), &mut before, &mut Vec::new());
    let used = summary.used as usize;
    let mut want = vec![0u8; used];
    let old = before.copies[0];
    let old_runs = before.copy_runs(&old).to_vec();
    for &(a, at, n) in &old_runs {
        want[at as usize..at as usize + n].copy_from_slice(held(a, a + n));
    }
    let mut old_words: Vec<u32> = Vec::new();
    for &(a, b) in ranges.iter().filter(|&&(a, b)| short(a, b - a)) {
        for offset in (a..b).step_by(4) {
            old_words.push(offset as u32);
        }
    }
    for (k, &offset) in old_words.iter().enumerate() {
        let at = old.pairs.0 as usize + k * 8;
        want[at..at + 4].copy_from_slice(&offset.to_le_bytes());
        want[at + 4..at + 8].copy_from_slice(&held(offset as usize, offset as usize + 4)[..4]);
    }
    let mut got = vec![0u8; used];
    let mut filled = vec![false; used];
    let mut stray = 0u64;
    for &(off, at, n) in plan.copy_runs(copy) {
        let k = old_runs.partition_point(|r| r.0 + r.2 <= off);
        match old_runs.get(k) {
            Some(&(a, oat, on)) if a <= off && off + n <= a + on => {
                let pos = oat as usize + (off - a);
                got[pos..pos + n].copy_from_slice(&mirror[at as usize..at as usize + n]);
                filled[pos..pos + n].iter_mut().for_each(|f| *f = true);
            }
            _ => stray += n as u64,
        }
    }
    let mut pairs: Vec<[u32; 2]> = Vec::new();
    let (first, more) = (copy.extra.0 as usize, copy.extra.1 as usize);
    for &(at, words) in std::iter::once(&copy.pairs).chain(&plan.extra[first..first + more]) {
        for k in 0..words as usize {
            let p = at as usize + k * 8;
            let word = |q: usize| u32::from_le_bytes(mirror[q..q + 4].try_into().unwrap_or([0; 4]));
            pairs.push([word(p), word(p + 4)]);
        }
    }
    pairs.sort_unstable_by_key(|p| p[0]);
    if pairs.len() != old_words.len() {
        stray += (pairs.len().abs_diff(old_words.len()) * 4) as u64;
    }
    for (k, p) in pairs.iter().take(old_words.len()).enumerate() {
        let at = old.pairs.0 as usize + k * 8;
        got[at..at + 4].copy_from_slice(&p[0].to_le_bytes());
        got[at + 4..at + 8].copy_from_slice(&p[1].to_le_bytes());
        filled[at..at + 8].iter_mut().for_each(|f| *f = true);
    }
    let offset_of = |pos: usize| -> usize {
        if pos >= old.pairs.0 as usize {
            old_words
                .get((pos - old.pairs.0 as usize) / 8)
                .map_or(usize::MAX, |&o| o as usize)
        } else {
            let k = old_runs.partition_point(|r| r.1 as usize + r.2 <= pos);
            old_runs
                .get(k)
                .map_or(usize::MAX, |r| r.0 + (pos - r.1 as usize))
        }
    };
    let sent = |pos: usize| -> bool {
        if pos >= old.pairs.0 as usize {
            pos < old.pairs.0 as usize + old_words.len() * 8
        } else {
            let k = old_runs.partition_point(|r| r.1 as usize + r.2 <= pos);
            old_runs.get(k).is_some_and(|r| r.1 as usize <= pos)
        }
    };
    let (mut compared, mut differ, mut said) = (0u64, stray, 0);
    if stray != 0 {
        say(
            usize::MAX,
            format!(
                "{} pairs, {} bytes of runs",
                old_words.len(),
                summary.total_run_bytes
            ),
            format!("{} pairs, {stray} bytes outside", pairs.len()),
        );
        said += 1;
    }
    for pos in (0..used).filter(|&p| sent(p)) {
        compared += 1;
        if !filled[pos] || want[pos] != got[pos] {
            differ += 1;
            if said < 16 {
                said += 1;
                let got = if filled[pos] {
                    format!("{:#04x}", got[pos])
                } else {
                    "nothing".into()
                };
                say(offset_of(pos), format!("{:#04x}", want[pos]), got);
            }
        }
    }
    (compared, differ)
}

fn say() {
    let frame = crate::frame::current();
    let last = SAID_AT.load(Ordering::Relaxed);
    if last == u64::MAX {
        SAID_AT.store(frame, Ordering::Relaxed);
        return;
    }
    if frame < last.saturating_add(EVERY)
        || SAID_AT
            .compare_exchange(last, frame, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    let frames = (frame - last).max(1) as f64;
    let [one_pass, fresh, takes, no_window, no_room, compared, differ] =
        ONE.each_ref().map(|c| c.swap(0, Ordering::Relaxed));
    let dropped = one::DROPPED.swap(0, Ordering::Relaxed);
    let mb = |b: u64| b as f64 / frames / (1 << 20) as f64;
    tracing::info!(
        "send in one pass (VICTORY_SEND_ONEPASS), per frame over {frames:.0}: {:.1} MB written by the refreshes, \
         {:.1} MB taken out of the CPU sides as before; {takes} takes, {no_window} without a window, {no_room} whose \
         window was too small, {dropped} records a write came under{}",
        mb(one_pass),
        mb(fresh),
        if one::mode() == Mode::Check {
            format!("; check: {compared} bytes compared, {differ} differ")
        } else {
            String::new()
        }
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rng(seed: &mut u64) -> usize {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        (*seed >> 8) as usize
    }

    #[test]
    fn short_is_send_short() {
        for at in 0..64 {
            for len in 0..600 {
                assert_eq!(short(at, len), one::short(at, len), "{at} {len}");
            }
        }
    }

    #[test]
    fn old_used_is_plan_used() {
        let mut seed = 77u64;
        for _ in 0..200 {
            let mut all = Vec::new();
            for _ in 0..1 + rng(&mut seed) % 5 {
                let mut ranges = Vec::new();
                let mut at = rng(&mut seed) % 64;
                for _ in 0..rng(&mut seed) % 30 {
                    at += 1 + rng(&mut seed) % 900;
                    let n = 1 + rng(&mut seed) % 700;
                    ranges.push((at, at + n));
                    at += n;
                }
                all.push(ranges);
            }
            let mut plan = PlanBuffers::take();
            let summary =
                plan_dirty_ranges(all.iter().map(Vec::as_slice), &mut plan, &mut Vec::new());
            assert_eq!(old_used(all.iter().map(Vec::as_slice)), summary.used);
        }
    }

    #[test]
    fn check_finds_the_one_pass_the_same() {
        let _one = one::TEST_WINDOW.lock().unwrap_or_else(|e| e.into_inner());
        one::force_on();
        const LEN: usize = 5 * 65536 + 100;
        let mut seed = 0xfeed_f00d_1234_5678u64;
        let mut compared_all = 0;
        for round in 0..120 {
            let cap = 2 << 20;
            let mut window = vec![0u8; cap];
            let mut cpu = vec![0u8; LEN];
            for (i, b) in cpu.iter_mut().enumerate() {
                *b = (i * 13 + round) as u8;
            }
            let slot = one::Slot::default();
            let mut dirty: Vec<(usize, usize)> = Vec::new();
            unsafe { one::open(window.as_mut_ptr() as usize, cap, 0) };
            for _ in 0..1 + rng(&mut seed) % 8 {
                if rng(&mut seed).is_multiple_of(4) {
                    let a = rng(&mut seed) % LEN;
                    let b = (a + 1 + rng(&mut seed) % 3000).min(LEN);
                    cpu[a..b].iter_mut().for_each(|v| *v = v.wrapping_add(9));
                    slot.forget(a, b);
                    dirty.push((a, b));
                    continue;
                }
                let mut em = one::begin(&slot, cpu.as_ptr()).expect("open");
                let mut at = (rng(&mut seed) % (LEN / 2)) & !3;
                for _ in 0..1 + rng(&mut seed) % 30 {
                    at += (rng(&mut seed) % 400) & !3;
                    let n = match rng(&mut seed) % 3 {
                        0 => 4 * (1 + rng(&mut seed) % 60),
                        1 => 65536 - at % 65536 + 4 * (rng(&mut seed) % 50),
                        _ => 4 * (1 + rng(&mut seed) % 9000),
                    };
                    if at + n > LEN {
                        break;
                    }
                    cpu[at..at + n].iter_mut().for_each(|v| *v ^= 0xa5);
                    let mut a = at;
                    while a < at + n {
                        let e = ((a / 65536 + 1) * 65536).min(at + n);
                        em.run(a, e - a);
                        dirty.push((a, e));
                        a = e;
                    }
                    at += n;
                }
                em.finish();
            }
            let closed = one::close().expect("open");
            dirty.sort_unstable();
            let mut ranges: Vec<(usize, usize)> = Vec::new();
            for (a, b) in dirty {
                match ranges.last_mut() {
                    Some(last) if a <= last.1 => last.1 = last.1.max(b),
                    _ => ranges.push((a, b)),
                }
            }
            let out = one::plan_copy(&ranges, slot.drain(closed.number));
            let mut plan = PlanBuffers::take();
            let mut tail = (closed.top as u64).next_multiple_of(16);
            for &(off, src, len) in &out.runs {
                match src {
                    Some(mem) => plan.runs.push((off, mem as u64, len)),
                    None => {
                        plan.runs.push((off, tail, len));
                        window[tail as usize..tail as usize + len]
                            .copy_from_slice(&cpu[off..off + len]);
                        tail += (len as u64).next_multiple_of(16);
                    }
                }
            }
            let mut words = 0u32;
            let mut to = tail as usize;
            for &(a, b) in &out.fresh_pairs {
                for offset in (a..b).step_by(4) {
                    window[to..to + 4].copy_from_slice(&(offset as u32).to_le_bytes());
                    window[to + 4..to + 8].copy_from_slice(&cpu[offset..offset + 4]);
                    to += 8;
                    words += 1;
                }
            }
            plan.extra
                .extend(out.rec_pairs.iter().map(|&(m, n)| (m as u64, n)));
            let copy = Copy {
                runs_start: 0,
                runs_len: plan.runs.len(),
                pairs: (tail, words),
                extra: (0, out.rec_pairs.len() as u32),
            };
            plan.copies.push(copy);
            let held = |a: usize, b: usize| &cpu[a..b];
            let mut said = Vec::new();
            let (compared, differ) = check(&ranges, held, &copy, &plan, &window, &mut |o, w, g| {
                said.push((o, w, g))
            });
            assert_eq!(differ, 0, "round {round}: {said:?}");
            let sent: usize = ranges
                .iter()
                .map(|r| {
                    if one::short(r.0, r.1 - r.0) {
                        (r.1 - r.0) * 2
                    } else {
                        r.1 - r.0
                    }
                })
                .sum();
            assert_eq!(compared as usize, sent, "round {round}");
            compared_all += compared;
            if let Some(&(off, Some(mem), _)) = out.runs.iter().find(|r| r.1.is_some()) {
                window[mem] ^= 1;
                let mut said = Vec::new();
                let (_, differ) = check(&ranges, held, &copy, &plan, &window, &mut |o, w, g| {
                    said.push((o, w, g))
                });
                assert_eq!(differ, 1);
                assert_eq!(said[0].0, off);
            }
        }
        assert!(compared_all > 0);
    }

    #[test]
    fn the_window_is_sized_by_the_last_takes() {
        assert_eq!(window_size(&[0; 8]), None);
        assert_eq!(
            window_size(&[16 << 20, 0, 8 << 20]),
            Some((20 << 20) + (4 << 20))
        );
        assert_eq!(window_size(&[800 << 20, 0, 40 << 20]), Some(MAX_WINDOW));
    }
}
