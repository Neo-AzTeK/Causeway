//! Diagnostics, `VICTORY_PROBE_OVERLAP=1`: how much of a submission's
//! preparing could run while the GPU still runs the one before it
//! (`docs/TODO/overlap-submissions.md`).
//!
//! Today a submission is prepared only once the one before it is complete
//! and copied back (`Host::submit`). Preparing the next one earlier is
//! correct only up to its first step that reads or writes memory the
//! running one's shaders write: title bytes copied into a copy there (the
//! GPU's bytes would be covered), title memory read there (it would miss
//! the copy-back), or a snapshot taken there (it would miss the GPU's
//! bytes). With `VICTORY_ASYNC=1`, the wait at a submission's start is how
//! long it was ready while the one before ran.
//!
//! Per submission this keeps: that wait, the preparing time before its
//! first such step (all of it with none), and the bytes and steps that hit,
//! by kind. What one may overlap is the smaller of the wait and the time
//! before the first hit (`copystat`'s "overlap probe" line).
//!
//! The ranges the last submission's shaders wrote are the ranges its lists
//! declared and the pages they marked (title addresses; an alias of a page
//! at another address is not seen).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::copystat::{C, add};

/// Whether the probe is on.
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_PROBE_OVERLAP").is_ok_and(|v| v.trim() == "1"))
}

/// What a step of the next submission did over the last one's writes.
#[derive(Clone, Copy)]
pub(crate) enum Hit {
    /// Title bytes copied into a copy (a refresh).
    Refresh,
    /// Title memory read or written by a copy step (`Step::Copy`, `Fill`).
    Copy,
    /// A snapshot of a range its shaders write.
    Snapshot,
}

/// The ranges `[from, to)` the last submission's shaders wrote, sorted and
/// merged.
static WRITTEN: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

/// The submission being prepared: when it started (microseconds since
/// [`epoch`]), the wait before it, and when it first hit (0: not yet).
static STARTED: AtomicU64 = AtomicU64::new(0);
static WAITED: AtomicU64 = AtomicU64::new(0);
static FIRST_HIT: AtomicU64 = AtomicU64::new(0);

fn epoch() -> u64 {
    static AT: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    AT.get_or_init(std::time::Instant::now)
        .elapsed()
        .as_micros() as u64
        + 1
}

/// Merges ranges into sorted, disjoint ones.
fn merged(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    ranges.retain(|&(a, b)| a < b);
    ranges.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (a, b) in ranges {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// Bytes of `[from, to)` inside the sorted, disjoint `ranges`.
fn overlap(ranges: &[(usize, usize)], from: usize, to: usize) -> usize {
    let first = ranges.partition_point(|&(_, b)| b <= from);
    ranges[first..]
        .iter()
        .take_while(|&&(a, _)| a < to)
        .map(|&(a, b)| b.min(to) - a.max(from))
        .sum()
}

/// After a submission ran, at its copy-back: the ranges its shaders wrote.
pub(crate) fn written(ranges: impl Iterator<Item = (usize, usize)>) {
    if !on() {
        return;
    }
    *WRITTEN.lock().unwrap_or_else(|e| e.into_inner()) = merged(ranges.collect());
}

/// A submission starts preparing, after waiting `waited` for the last.
pub(crate) fn begin(waited: std::time::Duration) {
    if !on() {
        return;
    }
    STARTED.store(epoch(), Relaxed);
    WAITED.store(waited.as_micros() as u64, Relaxed);
    FIRST_HIT.store(0, Relaxed);
}

/// A step of the submission being prepared reads or writes `[from, to)`.
pub(crate) fn touch(kind: Hit, from: usize, to: usize) {
    if !on() || from >= to || STARTED.load(Relaxed) == 0 {
        return;
    }
    let bytes = overlap(&WRITTEN.lock().unwrap_or_else(|e| e.into_inner()), from, to);
    if bytes == 0 {
        return;
    }
    let _ = FIRST_HIT.compare_exchange(0, epoch(), Relaxed, Relaxed);
    let (steps, counted) = match kind {
        Hit::Refresh => (C::OverlapRefreshHits, C::OverlapRefreshBytes),
        Hit::Copy => (C::OverlapCopyHits, C::OverlapCopyBytes),
        Hit::Snapshot => (C::OverlapSnapshotHits, C::OverlapSnapshotBytes),
    };
    add(steps, 1);
    add(counted, bytes as u64);
}

/// The submission's preparing is done.
pub(crate) fn prepared() {
    if !on() {
        return;
    }
    let started = STARTED.swap(0, Relaxed);
    if started == 0 {
        return;
    }
    let now = epoch();
    let hit = FIRST_HIT.load(Relaxed);
    let free = if hit == 0 {
        now - started
    } else {
        hit.saturating_sub(started)
    };
    let waited = WAITED.load(Relaxed);
    add(C::OverlapSubmissions, 1);
    add(C::OverlapPreparedUs, now - started);
    add(C::OverlapWaitUs, waited);
    add(C::OverlapFreeUs, free);
    add(C::OverlapGainUs, free.min(waited));
    if hit != 0 {
        add(C::OverlapHitSubmissions, 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_merge_and_overlaps_count_bytes_inside() {
        let r = merged(vec![(30, 40), (10, 20), (15, 25), (5, 5), (40, 41)]);
        assert_eq!(r, vec![(10, 25), (30, 41)]);
        assert_eq!(overlap(&r, 0, 10), 0);
        assert_eq!(overlap(&r, 0, 12), 2);
        assert_eq!(overlap(&r, 20, 35), 5 + 5);
        assert_eq!(overlap(&r, 41, 100), 0);
        assert_eq!(overlap(&r, 0, 100), 15 + 11);
    }
}
