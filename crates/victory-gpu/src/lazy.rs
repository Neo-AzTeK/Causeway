//! Disk loads the title's memory is left without (`docs/memory-design.md`,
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

    /// What names its bytes across runs ([`Source::key`]).
    pub fn key(&self) -> Option<Vec<u8>> {
        self.key.get_or_init(|| self.source.key()).clone()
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
/// in order, as pieces of disk loads and, where no load covers it, bytes
/// put aside from what it held. Loads at addresses off the page grid (the
/// title streams textures in 64 KiB requests at any 2 KiB) cover their
/// first and last pages only in part: a later load may cover the rest.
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
    /// What the page held there, out of a copy of the whole page.
    Held(Arc<Held>),
    /// What the page holds there, in memory: a filled page's part no load
    /// covers.
    Memory,
}

/// A page's bytes put aside, counted in the ledger while kept.
pub(crate) struct Held(Box<[u8]>);

impl Held {
    pub(crate) fn new(page: &[u8]) -> Arc<Held> {
        crate::ledger::add(crate::ledger::Owner::LazyHeld, page.len() as i64);
        Arc::new(Held(page.into()))
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        crate::ledger::add(crate::ledger::Owner::LazyHeld, -(self.0.len() as i64));
    }
}

impl Bytes {
    fn same(&self, other: &Bytes) -> bool {
        match (self, other) {
            (Bytes::Load(a, x), Bytes::Load(b, y)) => Arc::ptr_eq(a, b) && x == y,
            (Bytes::Held(a), Bytes::Held(b)) => Arc::ptr_eq(a, b),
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
            held => held.clone(),
        };
        Piece { from, to: self.to, bytes }
    }

    /// Whether `next` goes on where this ends, from the same bytes.
    fn runs_on(&self, next: &Piece) -> bool {
        self.to == next.from
            && match (&self.bytes, &next.bytes) {
                (Bytes::Load(a, x), Bytes::Load(b, y)) => Arc::ptr_eq(a, b) && x + (self.to - self.from) == *y,
                (Bytes::Held(a), Bytes::Held(b)) => Arc::ptr_eq(a, b),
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

    /// A page that held `held` (its size), now a load's bytes from `at` on
    /// over `[from, to)`. `was`: what the page was until now, filled from
    /// loads: their pieces stay theirs.
    pub(crate) fn part(held: &[u8], was: Option<&Page>, from: usize, to: usize, load: Arc<Load>, at: usize) -> Page {
        let held = Held::new(held);
        let mut page = match was {
            Some(was) => Page(
                was.0
                    .iter()
                    .map(|p| match p.bytes {
                        Bytes::Memory => Piece { bytes: Bytes::Held(held.clone()), ..p.clone() },
                        _ => p.clone(),
                    })
                    .collect(),
            ),
            None => Page(vec![Piece { from: 0, to: held.0.len(), bytes: Bytes::Held(held) }]),
        };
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

    /// The page's bytes `[from, from + out.len())`; false if a load's cannot
    /// be read.
    pub(crate) fn read(&self, from: usize, out: &mut [u8]) -> bool {
        let end = from + out.len();
        self.0.iter().filter(|p| p.to > from && p.from < end).all(|p| {
            let (a, b) = (p.from.max(from), p.to.min(end));
            let dst = &mut out[a - from..b - from];
            match &p.bytes {
                Bytes::Load(load, at) => load.bytes(at + (a - p.from), dst),
                Bytes::Held(held) => {
                    dst.copy_from_slice(&held.0[a..b]);
                    true
                }
                Bytes::Memory => false,
            }
        })
    }

    /// The page once filled: its loads' pieces, the rest in memory (the
    /// bytes put aside are there now).
    pub(crate) fn filled(&self) -> Page {
        let mut out: Vec<Piece> = Vec::with_capacity(self.0.len());
        for p in &self.0 {
            let p = match p.bytes {
                Bytes::Load(..) => p.clone(),
                _ => Piece { bytes: Bytes::Memory, ..p.clone() },
            };
            match out.last_mut() {
                Some(last) if last.runs_on(&p) => last.to = p.to,
                _ => out.push(p),
            }
        }
        Page(out)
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
}
