//! `VICTORY_OVERLAP=1` (with `VICTORY_ASYNC=1`): a submission is prepared
//! while the GPU still runs the one before it, up to its first step over
//! what that one's shaders write; there it waits for it, then goes on as
//! before (`docs/TODO/overlap-submissions.md`). Off by default.
//!
//! What the running submission may write is known when it is submitted
//! ([`Writes`]): the ranges its lists declare, by copy and by 64 KiB page
//! (and the pages showing the same memory at other addresses), and the
//! pages its in-place work writes, and for a list whose shaders write
//! through a view heap's views, the heap's unordered ranges. A list whose
//! shaders write through the page table declares nothing it may write:
//! then nothing is prepared early. Neither is a submission naming a list
//! the running one names.
//!
//! Steps of the next one wait first ([`land`]) where they:
//! - copy title bytes into a copy over those pages (a refresh would cover
//!   the GPU's bytes, and title memory lacks them until the copy-back);
//! - snapshot a range over those pages (a copy keeps each submission's
//!   snapshot and declared ranges apart, `Shadow::writing`, but the bytes
//!   there are not final until the running one is done);
//! - copy title memory over those pages (`Step::Copy`, `Step::Fill`), or
//!   run work whose memory is unknown (`Step::Run`);
//! - read a texture's memory over those pages.
//!
//! Everything after the steps (in-place lending, residency, mark
//! read-back, the lists' run) waits too ([`finish`]): only preparing
//! overlaps. Our own objects a submission holds until it has run are
//! pooled, so the next takes others.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use crate::watch::PAGE;

/// Whether submissions are prepared early.
pub(crate) fn on() -> bool {
    #[cfg(test)]
    if tests::ON.load(Relaxed) {
        return true;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_OVERLAP").is_ok_and(|v| v.trim() == "1"))
}

/// Why preparing waited for the running submission.
#[derive(Clone, Copy)]
pub(crate) enum Reason {
    /// A refresh over its pages.
    Refresh,
    /// A snapshot over its pages.
    Snapshot,
    /// A title copy over its pages, or work of unknown memory.
    Copy,
    /// A texture's memory over its pages.
    Texture,
    /// A page table it reads, to be rewritten.
    Table,
    /// The steps are done.
    End,
}

/// Why a submission's writes are not known.
#[derive(Clone, Copy)]
pub(crate) enum Undeclared {
    /// Its shaders write through the page table.
    Table,
    /// Its shaders write through views of a heap the list does not name.
    Views,
}

/// What a submission left running may write, known when it was submitted.
#[derive(Default)]
pub(crate) struct Writes {
    /// 64 KiB-aligned page ranges, sorted and merged.
    pages: Vec<(usize, usize)>,
    /// The ranges declared, by copy (`Arc::as_ptr`), as the copy keeps
    /// them (`Shadow::writing`).
    declared: HashMap<usize, Vec<(usize, usize)>>,
    /// Its lists (by address).
    lists: HashSet<usize>,
    /// The view heaps whose page tables its shaders read (`crate::memory`).
    tables: HashSet<usize>,
    /// Shaders write memory no range declares.
    anywhere: Option<Undeclared>,
}

impl Writes {
    /// From the ranges declared (copy, from, to), the ranges written in
    /// place, the lists, the page tables read and whether any writes
    /// undeclared; `aliases` gives the other addresses showing a page.
    pub(crate) fn new(
        declared: impl Iterator<Item = (usize, usize, usize)>,
        in_place: impl Iterator<Item = (usize, usize)>,
        lists: impl Iterator<Item = usize>,
        tables: impl Iterator<Item = usize>,
        anywhere: Option<Undeclared>,
        aliases: impl Fn(usize) -> Vec<usize>,
    ) -> Writes {
        let mut by_copy: HashMap<usize, Vec<(usize, usize)>> = HashMap::new();
        let mut ranges = Vec::new();
        for (copy, from, to) in declared {
            by_copy.entry(copy).or_default().push((from, to));
            ranges.push((from, to));
        }
        ranges.extend(in_place);
        let mut pages = Vec::new();
        for (from, to) in ranges.into_iter().filter(|&(a, b)| a < b) {
            let (first, last) = (from / PAGE, to.div_ceil(PAGE));
            pages.push((first * PAGE, last * PAGE));
            for page in first..last {
                pages.extend(aliases(page * PAGE).into_iter().map(|at| (at, at + PAGE)));
            }
        }
        Writes {
            pages: merged(pages),
            declared: by_copy,
            lists: lists.collect(),
            tables: tables.collect(),
            anywhere,
        }
    }

    /// The parts of `[from, to)` on its pages.
    fn parts(&self, from: usize, to: usize) -> Vec<(usize, usize)> {
        let first = self.pages.partition_point(|&(_, b)| b <= from);
        self.pages[first..]
            .iter()
            .take_while(|&&(a, _)| a < to)
            .map(|&(a, b)| (a.max(from), b.min(to)))
            .collect()
    }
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

/// The submission left running, from its submission to its completion.
static RUNNING: Mutex<Option<Arc<Writes>>> = Mutex::new(None);

/// The running submission's writes while the next one is prepared early;
/// `ACTIVE` mirrors whether there are any.
static EARLY: Mutex<Option<Arc<Writes>>> = Mutex::new(None);
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// The submission being prepared, counted from 1: a copy keeps what each
/// one declared apart (`Shadow::writing`).
static EPOCH: AtomicU64 = AtomicU64::new(0);

/// The epoch of the submission being prepared.
pub(crate) fn epoch() -> u64 {
    EPOCH.load(Relaxed)
}

/// A submission starts preparing: a new epoch.
pub(crate) fn next_epoch() {
    EPOCH.fetch_add(1, Relaxed);
}

/// Microseconds waited at [`land`] in this preparation.
static WAITED: AtomicU64 = AtomicU64::new(0);

/// When the early preparation began (diagnostics).
#[cfg(feature = "diagnostics")]
static BEGAN: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// A submission is left running with `writes`; `None` once it is complete
/// (under the host's flight lock, before it says so).
pub(crate) fn running(writes: Option<Arc<Writes>>) {
    *RUNNING.lock().unwrap_or_else(|e| e.into_inner()) = writes;
}

/// A submission of `lists` starts preparing while one may run (`busy`):
/// whether it goes on without waiting for it.
pub(crate) fn begin(busy: bool, lists: &[usize]) -> bool {
    WAITED.store(0, Relaxed);
    if !on() || !busy {
        return false;
    }
    let Some(writes) = RUNNING.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
        return false;
    };
    let shared = lists.iter().any(|l| writes.lists.contains(l));
    if writes.anywhere.is_some() || shared {
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(
            match writes.anywhere {
                Some(Undeclared::Table) => crate::copystat::C::OverlapNeverTable,
                Some(Undeclared::Views) => crate::copystat::C::OverlapNeverViews,
                None => crate::copystat::C::OverlapNeverList,
            },
            1,
        );
        return false;
    }
    *EARLY.lock().unwrap_or_else(|e| e.into_inner()) = Some(writes);
    ACTIVE.store(true, Relaxed);
    #[cfg(feature = "diagnostics")]
    {
        crate::copystat::add(crate::copystat::C::OverlapEarly, 1);
        *BEGAN.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
    }
    true
}

/// Whether a submission is being prepared early.
pub(crate) fn early() -> bool {
    ACTIVE.load(Relaxed)
}

/// The running submission is complete (`Host::wait_landed` saw it):
/// nothing is early any more.
pub(crate) fn landed() {
    if ACTIVE.swap(false, Relaxed) {
        *EARLY.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Waits for the running submission, if preparing early.
pub(crate) fn land(reason: Reason) {
    if !early() {
        return;
    }
    let Some(host) = crate::host::host() else {
        landed();
        return;
    };
    let started = std::time::Instant::now();
    host.wait_landed();
    landed();
    let us = started.elapsed().as_micros() as u64;
    WAITED.fetch_add(us, Relaxed);
    #[cfg(feature = "diagnostics")]
    {
        use crate::copystat::{C, add};
        add(C::OverlapLandUs, us);
        if let Some(began) = BEGAN.lock().unwrap_or_else(|e| e.into_inner()).take() {
            add(C::OverlapEarlyUs, (started - began).as_micros() as u64);
        }
        add(
            match reason {
                Reason::Refresh => C::OverlapByRefresh,
                Reason::Snapshot => C::OverlapBySnapshot,
                Reason::Copy => C::OverlapByCopy,
                Reason::Texture => C::OverlapByTexture,
                Reason::Table => C::OverlapByTable,
                Reason::End => C::OverlapByEnd,
            },
            1,
        );
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = reason;
}

/// The steps are done: waits if still early. Returns the time waited in
/// this preparation (not preparing).
pub(crate) fn finish() -> std::time::Duration {
    land(Reason::End);
    std::time::Duration::from_micros(WAITED.swap(0, Relaxed))
}

/// The running submission's writes, if preparing early.
fn writes() -> Option<Arc<Writes>> {
    if !early() {
        return None;
    }
    EARLY.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The parts of `[from, to)` the running submission may write; none
/// unless preparing early.
pub(crate) fn parts(from: usize, to: usize) -> Vec<(usize, usize)> {
    writes().map_or_else(Vec::new, |w| w.parts(from, to))
}

/// A step reads or writes title memory `[from, to)`: waits first if the
/// running submission may write there.
pub(crate) fn pages(reason: Reason, from: usize, to: usize) {
    if from < to && !parts(from, to).is_empty() {
        land(reason);
    }
}

/// A step snapshots `[from, to)` of a copy: waits first if the running
/// submission may write those pages.
pub(crate) fn snapshot(from: usize, to: usize) {
    if writes().is_some_and(|w| !w.parts(from, to).is_empty()) {
        land(Reason::Snapshot);
    }
}

/// Whether the running submission reads the page table of view heap
/// `key` (rewriting it must wait); false unless preparing early.
pub(crate) fn reads_table(key: usize) -> bool {
    writes().is_some_and(|w| w.tables.contains(&key))
}

/// Whether `[from, to)` is a range of `copy` the running submission
/// declared (one of the copy's pending ranges is then its, not the
/// preparing one's); false unless preparing early.
pub(crate) fn running_range(copy: usize, from: usize, to: usize) -> bool {
    writes().is_some_and(|w| w.declared.get(&copy).is_some_and(|r| r.contains(&(from, to))))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// On for the test that sets it, under `memory::tests::tables`, which
    /// every test that submits holds.
    pub(crate) static ON: AtomicBool = AtomicBool::new(false);

    fn writes(anywhere: Option<Undeclared>) -> Writes {
        let p = PAGE;
        Writes::new(
            [(1, 3 * p + 8, 3 * p + 16), (2, 10 * p, 12 * p)].into_iter(),
            [(20 * p + 1, 20 * p + 2)].into_iter(),
            [7usize].into_iter(),
            [9usize].into_iter(),
            anywhere,
            |at| if at == 3 * PAGE { vec![40 * PAGE] } else { Vec::new() },
        )
    }

    #[test]
    fn writes_cover_whole_pages_their_aliases_and_in_place_ranges() {
        let w = writes(None);
        let p = PAGE;
        assert_eq!(w.pages, vec![(3 * p, 4 * p), (10 * p, 12 * p), (20 * p, 21 * p), (40 * p, 41 * p)]);
        // Another range on the declared range's page is over it.
        assert_eq!(w.parts(3 * p, 3 * p + 4), vec![(3 * p, 3 * p + 4)]);
        assert!(w.parts(4 * p, 10 * p).is_empty());
        assert_eq!(w.parts(11 * p, 21 * p), vec![(11 * p, 12 * p), (20 * p, 21 * p)]);
        assert_eq!(w.parts(40 * p + 5, 50 * p), vec![(40 * p + 5, 41 * p)]);
        assert_eq!(w.declared.get(&1), Some(&vec![(3 * p + 8, 3 * p + 16)]));
    }

    #[test]
    fn nothing_is_early_over_undeclared_writes_or_a_list_it_names() {
        let _tables = crate::memory::tests::tables();
        running(Some(Arc::new(writes(Some(Undeclared::Table)))));
        ON.store(true, Relaxed);
        assert!(!begin(true, &[1]), "writes undeclared");
        running(Some(Arc::new(writes(None))));
        assert!(!begin(true, &[7]), "a list it names");
        assert!(!begin(false, &[1]), "nothing running");
        assert!(begin(true, &[1]));
        assert!(early());
        let p = PAGE;
        assert!(running_range(1, 3 * p + 8, 3 * p + 16));
        assert!(!running_range(1, 3 * p, 3 * p + 16));
        assert_eq!(parts(0, 4 * p), vec![(3 * p, 4 * p)]);
        assert!(reads_table(9) && !reads_table(8));
        landed();
        assert!(!early() && parts(0, 4 * p).is_empty() && !running_range(1, 3 * p + 8, 3 * p + 16));
        ON.store(false, Relaxed);
        running(None);
    }
}
