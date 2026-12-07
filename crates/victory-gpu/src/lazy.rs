//! Disk loads the title's memory is left without (`docs/memory.md`,
//! "Assets come from disk"). The runtime's DirectStorage hands each load
//! over as a [`Load`]: where its bytes come from, decoded on demand. Whole
//! 64 KiB pages of its destination are then left as they are, without
//! access (`watch`), and nothing is written there:
//!
//! - our own reads of title memory (copies the GPU uses, texture uploads)
//!   decode the bytes from the load instead (`watch::read_lazy`);
//! - a title access faults, and the page is filled from the load first
//!   (`watch`'s handler), then behaves as any other page;
//! - our own writes, and the runtime's, fill the page before they land.
//!
//! What the GPU never needs and the title never reads again costs no
//! memory at all. Decoded compressed loads are kept in a small cache, so a
//! texture read page by page decodes once.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

/// Where a load's bytes come from.
pub trait Source: Send + Sync {
    /// Decoded bytes of the load.
    fn size(&self) -> usize;
    /// Whether any part needs the whole load decoded (compressed data).
    fn whole(&self) -> bool;
    /// Fills `out` with decoded bytes `[at, at + out.len())`; false if the
    /// file cannot be read or decoded.
    fn read(&self, at: usize, out: &mut [u8]) -> bool;
    /// What names these bytes across runs (the file, where in it, how
    /// encoded: [`crate::store`]'s recipes), `None` if nothing does.
    fn key(&self) -> Option<Vec<u8>> {
        None
    }
    /// Where the bytes come from, for diagnostics (a file and offset).
    fn describe(&self) -> String {
        String::new()
    }
    /// The host copy (by address) whose bytes these are, when they are what
    /// shaders wrote there and title memory has not taken yet (lazy
    /// copy-back, `crate::shadow`), not a disk load's.
    fn copy(&self) -> Option<usize> {
        None
    }
}

/// One load: its source, named by a number for the decode cache.
pub struct Load {
    id: u64,
    source: Box<dyn Source>,
    /// [`Source::key`], asked once (it names the file through the system).
    key: std::sync::OnceLock<Option<Vec<u8>>>,
}

impl Load {
    pub fn new(source: Box<dyn Source>) -> Arc<Load> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Arc::new(Load { id: NEXT.fetch_add(1, Relaxed), source, key: std::sync::OnceLock::new() })
    }

    /// Decoded bytes of the load.
    pub fn size(&self) -> usize {
        self.source.size()
    }

    /// Monotonic identifier for this load.
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// What names its bytes across runs ([`Source::key`]).
    pub fn key(&self) -> Option<Vec<u8>> {
        self.key.get_or_init(|| self.source.key()).clone()
    }

    /// [`Source::copy`].
    pub(crate) fn copy(&self) -> Option<usize> {
        self.source.copy()
    }

    /// Its number and where its bytes come from, for diagnostics.
    pub fn name(&self) -> String {
        format!("{} {}", self.id, self.source.describe())
    }

    /// Decoded bytes `[at, at + out.len())`.
    pub fn bytes(&self, at: usize, out: &mut [u8]) -> bool {
        if at.checked_add(out.len()).is_none_or(|end| end > self.source.size()) {
            return false;
        }
        if !self.source.whole() {
            crate::ledger::add(crate::ledger::Owner::SourceRead, out.len() as i64);
            return self.source.read(at, out);
        }
        let Some(decoded) = self.decoded() else {
            return false;
        };
        out.copy_from_slice(&decoded[at..at + out.len()]);
        true
    }

    /// The whole load decoded, from the cache or decoded now.
    fn decoded(&self) -> Option<Arc<Vec<u8>>> {
        if let Some(found) = cache().iter().find(|(id, _)| *id == self.id) {
            return Some(found.1.clone());
        }
        let mut bytes = vec![0; self.source.size()];
        crate::ledger::add(crate::ledger::Owner::SourceRead, bytes.len() as i64);
        if !self.source.read(0, &mut bytes) {
            return None;
        }
        let bytes = Arc::new(bytes);
        let mut cache = cache();
        cache.push_front((self.id, bytes.clone()));
        let mut total = 0;
        cache.retain(|(_, b)| {
            total += b.len();
            total <= CACHE_BYTES
        });
        crate::ledger::set(crate::ledger::Owner::DecodeCache, total.min(CACHE_BYTES) as i64);
        Some(bytes)
    }
}

/// What a 64 KiB title page left without bytes holds (`watch`): its bytes
/// in order, as pieces of disk loads and, where no load covers it, what
/// memory holds there. Loads at addresses off the page grid (the title
/// streams textures in 64 KiB requests at any 2 KiB) cover their first and
/// last pages only in part: a later load may cover the rest. Such a page
/// keeps its memory: its other part may be another resource the GPU uses
/// where it lies, which no protection keeps from it.
#[derive(Clone)]
pub(crate) struct Page(Vec<Piece>);

/// Bytes `[from, to)` of a [`Page`].
#[derive(Clone)]
pub(crate) struct Piece {
    pub(crate) from: usize,
    pub(crate) to: usize,
    pub(crate) bytes: Bytes,
}

#[derive(Clone)]
pub(crate) enum Bytes {
    /// The load's decoded bytes from this offset on.
    Load(Arc<Load>, usize),
    /// What the page's memory holds there.
    Memory,
}

impl Bytes {
    fn same(&self, other: &Bytes) -> bool {
        match (self, other) {
            (Bytes::Load(a, x), Bytes::Load(b, y)) => Arc::ptr_eq(a, b) && x == y,
            (Bytes::Memory, Bytes::Memory) => true,
            _ => false,
        }
    }
}

impl Piece {
    /// The piece's bytes from `from` on (`from` within it).
    fn starting(&self, from: usize) -> Piece {
        let bytes = match &self.bytes {
            Bytes::Load(load, at) => Bytes::Load(load.clone(), at + (from - self.from)),
            Bytes::Memory => Bytes::Memory,
        };
        Piece { from, to: self.to, bytes }
    }

    /// Whether `next` goes on where this ends, from the same bytes.
    fn runs_on(&self, next: &Piece) -> bool {
        self.to == next.from
            && match (&self.bytes, &next.bytes) {
                (Bytes::Load(a, x), Bytes::Load(b, y)) => Arc::ptr_eq(a, b) && x + (self.to - self.from) == *y,
                (Bytes::Memory, Bytes::Memory) => true,
                _ => false,
            }
    }
}

impl Page {
    /// A page that is a load's bytes `[at, at + len)`, `len` the page's size.
    pub(crate) fn whole(load: Arc<Load>, at: usize, len: usize) -> Page {
        Page(vec![Piece { from: 0, to: len, bytes: Bytes::Load(load, at) }])
    }

    /// A page of `len` bytes, now a load's bytes from `at` on over
    /// `[from, to)`, the rest what memory holds. `was`: what the page was
    /// until now, filled from loads: their pieces stay theirs.
    pub(crate) fn part(len: usize, was: Option<&Page>, from: usize, to: usize, load: Arc<Load>, at: usize) -> Page {
        let mut page = was.cloned().unwrap_or_else(|| Page(vec![Piece { from: 0, to: len, bytes: Bytes::Memory }]));
        page.put(from, to, load, at);
        page
    }

    /// `[from, to)` is now a load's bytes from `at` on: later loads go over
    /// earlier ones.
    pub(crate) fn put(&mut self, from: usize, to: usize, load: Arc<Load>, at: usize) {
        let mut out: Vec<Piece> = Vec::with_capacity(self.0.len() + 2);
        let mut new = Some(Piece { from, to, bytes: Bytes::Load(load, at) });
        for p in &self.0 {
            if p.from < from {
                out.push(Piece { to: p.to.min(from), ..p.clone() });
            }
            // The new piece goes after what lies before it.
            if p.to > from
                && let Some(n) = new.take()
            {
                out.push(n);
            }
            if p.to > to {
                out.push(p.starting(p.from.max(to)));
            }
        }
        if let Some(n) = new {
            out.push(n);
        }
        let mut merged: Vec<Piece> = Vec::with_capacity(out.len());
        for p in out {
            match merged.last_mut() {
                Some(last) if last.runs_on(&p) => last.to = p.to,
                _ => merged.push(p),
            }
        }
        self.0 = merged;
    }

    /// Whether `[from, to)` is loads' bytes alone.
    pub(crate) fn loaded(&self, from: usize, to: usize) -> bool {
        self.0.iter().filter(|p| p.to > from && p.from < to).all(|p| matches!(p.bytes, Bytes::Load(..)))
    }

    /// The page's bytes `[from, from + out.len())` where loads' (the rest
    /// of `out` as it was); false if a load's cannot be read.
    pub(crate) fn read(&self, from: usize, out: &mut [u8]) -> bool {
        let end = from + out.len();
        self.0.iter().filter(|p| p.to > from && p.from < end).all(|p| {
            let (a, b) = (p.from.max(from), p.to.min(end));
            match &p.bytes {
                Bytes::Load(load, at) => load.bytes(at + (a - p.from), &mut out[a - from..b - from]),
                Bytes::Memory => true,
            }
        })
    }

    /// Copies the loads' parts of `bytes` (the whole page) into `out`.
    pub(crate) fn copy_loads(&self, bytes: &[u8], out: &mut [u8]) {
        for p in &self.0 {
            if let Bytes::Load(..) = p.bytes {
                out[p.from..p.to].copy_from_slice(&bytes[p.from..p.to]);
            }
        }
    }

    /// Zeros the loads' parts of `out` (the whole page).
    pub(crate) fn zero_loads(&self, out: &mut [u8]) {
        for p in &self.0 {
            if let Bytes::Load(..) = p.bytes {
                out[p.from..p.to].fill(0);
            }
        }
    }

    /// Whether `other` is the same bytes (two addresses showing one
    /// physical page, left so by the same loads).
    pub(crate) fn same(&self, other: &Page) -> bool {
        self.0.len() == other.0.len()
            && self.0.iter().zip(&other.0).all(|(a, b)| a.from == b.from && a.to == b.to && a.bytes.same(&b.bytes))
    }

    pub(crate) fn pieces(&self) -> &[Piece] {
        &self.0
    }

    /// Whether every load it holds bytes of is host copy `copy`'s (a page
    /// a copy owes title memory, owed again by the same copy).
    pub(crate) fn owed_by(&self, copy: usize) -> bool {
        self.0.iter().all(|p| match &p.bytes {
            Bytes::Load(l, _) => l.copy() == Some(copy),
            Bytes::Memory => true,
        })
    }

    /// Whether `[from, to)` is host copy `copy`'s bytes from `at` on
    /// already: owing them again changes nothing.
    pub(crate) fn owes(&self, copy: usize, from: usize, to: usize, at: usize) -> bool {
        let mut next = from;
        for p in self.0.iter().filter(|p| p.to > from && p.from < to) {
            let Bytes::Load(l, x) = &p.bytes else {
                return false;
            };
            if p.from > next || l.copy() != Some(copy) || *x + (next - p.from) != at + (next - from) {
                return false;
            }
            next = p.to;
        }
        next >= to
    }

    /// Whether it holds bytes shaders wrote into a host copy
    /// ([`Source::copy`]).
    pub(crate) fn gpu_written(&self) -> bool {
        self.0.iter().any(|p| matches!(&p.bytes, Bytes::Load(l, _) if l.copy().is_some()))
    }

    /// A load the page holds bytes of, and its offset there, for trails
    /// (diagnostics; a trail names one load).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn a_load(&self) -> Option<(&Arc<Load>, usize)> {
        self.0.iter().find_map(|p| match &p.bytes {
            Bytes::Load(load, at) => Some((load, *at)),
            Bytes::Memory => None,
        })
    }
}

/// Bytes of decoded loads kept: a few of the largest textures.
const CACHE_BYTES: usize = 96 << 20;

#[allow(clippy::type_complexity)]
static CACHE: Mutex<VecDeque<(u64, Arc<Vec<u8>>)>> = Mutex::new(VecDeque::new());

fn cache() -> std::sync::MutexGuard<'static, VecDeque<(u64, Arc<Vec<u8>>)>> {
    CACHE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether loads leave title memory without bytes (`VICTORY_LAZY_LOADS=0`:
/// every load writes its destination, as before).
pub fn wanted() -> bool {
    static WANTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WANTED.get_or_init(|| std::env::var("VICTORY_LAZY_LOADS").map_or(true, |v| v != "0"))
}

/// Where loads leave the pages they cover in part so too
/// (`VICTORY_LAZY_PARTS`): nowhere by default (the title crashes in its
/// own code with them: something reads or writes such pages unseen), `1`
/// in every memory whole pages are left in, `pools` in write-watched
/// pools alone.
pub(crate) fn parts_wanted(view: bool) -> bool {
    // The tests check them.
    if cfg!(test) {
        return true;
    }
    static WANTED: std::sync::OnceLock<(bool, bool)> = std::sync::OnceLock::new();
    let (pools, views) = *WANTED.get_or_init(|| match std::env::var("VICTORY_LAZY_PARTS").as_deref() {
        Ok("1") => (true, true),
        Ok("pools") => (true, false),
        _ => (false, false),
    });
    if view { views } else { pools }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Counting(Vec<u8>, bool, std::sync::atomic::AtomicUsize);

    impl Source for Counting {
        fn size(&self) -> usize {
            self.0.len()
        }
        fn whole(&self) -> bool {
            self.1
        }
        fn read(&self, at: usize, out: &mut [u8]) -> bool {
            self.2.fetch_add(1, Relaxed);
            out.copy_from_slice(&self.0[at..at + out.len()]);
            true
        }
    }

    #[test]
    fn compressed_loads_decode_once_for_many_reads() {
        let data: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
        let load = Load::new(Box::new(Counting(data.clone(), true, Default::default())));
        let mut out = [0u8; 10];
        for at in [0, 100, 990] {
            assert!(load.bytes(at, &mut out));
            assert_eq!(out, data[at..at + 10]);
        }
        assert!(!load.bytes(995, &mut out), "past the end");
        let reads = cache().iter().filter(|(id, _)| *id == load.id).count();
        assert_eq!(reads, 1);
    }

    #[test]
    fn raw_loads_read_only_what_is_asked() {
        let load = Load::new(Box::new(Counting(vec![7; 100], false, Default::default())));
        let mut out = [0u8; 4];
        assert!(load.bytes(96, &mut out));
        assert_eq!(out, [7; 4]);
        assert!(!cache().iter().any(|(id, _)| *id == load.id));
    }

    /// A host copy's bytes, as lazy copy-back leaves them owed.
    struct Copy(usize);

    impl Source for Copy {
        fn size(&self) -> usize {
            1 << 20
        }
        fn whole(&self) -> bool {
            false
        }
        fn read(&self, _: usize, _: &mut [u8]) -> bool {
            true
        }
        fn copy(&self) -> Option<usize> {
            Some(self.0)
        }
    }

    #[test]
    fn a_page_owes_again_only_the_same_bytes() {
        let owed = |copy| Load::new(Box::new(Copy(copy)));
        // Copy 1's bytes from 0x1000 on over [0x100, 0x300), another load
        // of the same copy on after it.
        let mut page = Page::part(0x10000, None, 0x100, 0x200, owed(1), 0x1000);
        page.put(0x200, 0x300, owed(1), 0x1100);
        assert!(page.owes(1, 0x100, 0x300, 0x1000), "the same bytes in two pieces");
        assert!(page.owes(1, 0x180, 0x280, 0x1080), "a part of them");
        assert!(!page.owes(2, 0x100, 0x300, 0x1000), "another copy's");
        assert!(!page.owes(1, 0x100, 0x300, 0x2000), "other offsets");
        assert!(!page.owes(1, 0x0, 0x300, 0x0f00), "memory before them");
        page.put(0x200, 0x300, owed(1), 0x5000);
        assert!(!page.owes(1, 0x100, 0x300, 0x1000), "the second piece moved");
    }
}
