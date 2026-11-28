//! Textures detiled once and kept on disk (`docs/memory-design.md`,
//! "Textures detiled once, kept on disk"), under the cache folder's
//! `textures`, never in the repository.
//!
//! A texture whose memory is still the untouched bytes of one disk load
//! has a [`Recipe`]: what names the load's bytes ([`crate::lazy::Load::key`]),
//! where in the load it starts, hashes of the edge bytes that are in title
//! memory, the console layout and the host's footprints. The recipe's hash
//! names its entry: the host's bytes in the footprints' layout, as an
//! upload copies them, compressed. A changed file, layout, host GPU or
//! store format names another entry, so none is served stale.
//!
//! At run time an entry is read instead of decoding the load and detiling
//! ([`fetch`]); a recipe without one goes to the `wanted` list ([`want`]),
//! which `victory textures` works through before the next run ([`Store`]).

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use victory_formats::texture::{Desc, Dimension, Layout, Swizzle};
use victory_pipeline::{Cache, CacheKey, Converter};

/// The encoding of recipes and entries: a new one takes a new version,
/// which is part of every entry's key.
const VERSION: u32 = 1;

/// Starts an entry.
const MAGIC: &[u8; 4] = b"VTX1";

/// The `wanted` list's file in the store's folder.
const WANTED: &str = "wanted.bin";

/// Names the store's entries in the cache's keys.
struct Detiled;

impl Converter for Detiled {
    fn id(&self) -> &'static str {
        "texture.detile"
    }

    fn version(&self) -> u32 {
        VERSION
    }

    fn convert(&self, _: &[u8]) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("texture entries are made from a load's bytes (Store::build), not from their recipe")
    }
}

/// One subresource's place in the host's bytes
/// (`D3D12_PLACED_SUBRESOURCE_FOOTPRINT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Footprint {
    pub offset: u64,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub pitch: u32,
}

impl Footprint {
    pub(crate) fn of(f: &windows::Win32::Graphics::Direct3D12::D3D12_PLACED_SUBRESOURCE_FOOTPRINT) -> Footprint {
        Footprint {
            offset: f.Offset,
            width: f.Footprint.Width,
            height: f.Footprint.Height,
            depth: f.Footprint.Depth,
            pitch: f.Footprint.RowPitch,
        }
    }
}

/// What a texture's host bytes are made from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recipe {
    /// The load's key ([`crate::lazy::Source::key`]).
    pub source: Vec<u8>,
    /// Where in the load's decoded bytes the texture starts.
    pub at: u64,
    /// Byte ranges of the texture (from its start) held in title memory,
    /// not in lazy pages, with the hash of what memory held there: a build
    /// from the file must find the same bytes.
    pub edges: Vec<(u64, u64, [u8; 32])>,
    /// The console layout.
    pub desc: Desc,
    /// The host texture's format (`DXGI_FORMAT`).
    pub format: u32,
    /// Mips per array slice.
    pub mips: u32,
    /// Bytes of all subresources in the footprints' layout.
    pub total: u64,
    pub footprints: Vec<Footprint>,
    pub rows: Vec<u32>,
}

impl Recipe {
    /// Our own little-endian encoding (in keys and in the `wanted` list).
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(128 + self.source.len() + self.footprints.len() * 28);
        let n = |out: &mut Vec<u8>, v: u64| out.extend_from_slice(&v.to_le_bytes());
        n(&mut out, self.source.len() as u64);
        out.extend_from_slice(&self.source);
        n(&mut out, self.at);
        n(&mut out, self.edges.len() as u64);
        for (a, b, hash) in &self.edges {
            n(&mut out, *a);
            n(&mut out, *b);
            out.extend_from_slice(hash);
        }
        let d = &self.desc;
        let dimension = match d.dimension {
            Dimension::Tex1d => 1,
            Dimension::Tex2d => 2,
            Dimension::Tex3d => 3,
        };
        for v in [dimension, d.width, d.height, d.depth, d.mips, d.element_bytes, d.block, d.samples, d.swizzle.0] {
            n(&mut out, u64::from(v));
        }
        n(&mut out, u64::from(self.format));
        n(&mut out, u64::from(self.mips));
        n(&mut out, self.total);
        n(&mut out, self.footprints.len() as u64);
        for (f, &rows) in self.footprints.iter().zip(&self.rows) {
            for v in [f.offset, u64::from(f.width), u64::from(f.height), u64::from(f.depth), u64::from(f.pitch), u64::from(rows)] {
                n(&mut out, v);
            }
        }
        out
    }

    /// [`Recipe::encode`]'s bytes read back; `None` if they are not one.
    pub fn decode(bytes: &[u8]) -> Option<Recipe> {
        let mut r = Reader(bytes);
        let source = r.bytes()?.to_vec();
        let at = r.n()?;
        let edges = (0..r.count(48)?)
            .map(|_| Some((r.n()?, r.n()?, r.take(32)?.try_into().ok()?)))
            .collect::<Option<Vec<_>>>()?;
        let dimension = match r.n()? {
            1 => Dimension::Tex1d,
            2 => Dimension::Tex2d,
            3 => Dimension::Tex3d,
            _ => return None,
        };
        let mut v = || r.n().and_then(|v| u32::try_from(v).ok());
        let desc = Desc {
            dimension,
            width: v()?,
            height: v()?,
            depth: v()?,
            mips: v()?,
            element_bytes: v()?,
            block: v()?,
            samples: v()?,
            swizzle: Swizzle(v()?),
        };
        let (format, mips) = (v()?, v()?);
        let total = r.n()?;
        let count = r.count(48)?;
        let mut footprints = Vec::with_capacity(count);
        let mut rows = Vec::with_capacity(count);
        for _ in 0..count {
            let offset = r.n()?;
            let mut v = || r.n().and_then(|v| u32::try_from(v).ok());
            footprints.push(Footprint { offset, width: v()?, height: v()?, depth: v()?, pitch: v()? });
            rows.push(v()?);
        }
        r.0.is_empty().then_some(Recipe { source, at, edges, desc, format, mips, total, footprints, rows })
    }

    fn key(&self) -> CacheKey {
        CacheKey::new(&Detiled, &self.encode())
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(n)?;
        self.0 = rest;
        Some(head)
    }

    fn n(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = usize::try_from(self.n()?).ok()?;
        self.take(n)
    }

    /// A count of items at least `each` bytes long that the rest can hold.
    fn count(&mut self, each: usize) -> Option<usize> {
        let n = usize::try_from(self.n()?).ok()?;
        (n.checked_mul(each)? <= self.0.len()).then_some(n)
    }
}

/// An entry's bytes once read: the host's bytes, and whether a lossy
/// encoding made them (in a block format the recipe's format is not).
pub struct Entry {
    pub bytes: Vec<u8>,
    pub lossy: Option<u32>,
}

/// The store in a folder: entries by recipe, and the `wanted` list.
pub struct Store {
    cache: Cache,
    wanted: Mutex<(HashSet<CacheKey>, Option<std::fs::File>)>,
}

impl Store {
    /// Opens (creating) the store in `dir`; refuses folders inside the
    /// repository.
    pub fn open(dir: impl Into<PathBuf>) -> anyhow::Result<Store> {
        Ok(Store { cache: Cache::open(dir)?, wanted: Mutex::default() })
    }

    pub fn dir(&self) -> &Path {
        self.cache.root()
    }

    pub fn has(&self, recipe: &Recipe) -> bool {
        self.cache.has(&recipe.key())
    }

    /// The entry for `recipe`, if one is kept and reads back whole.
    pub fn get(&self, recipe: &Recipe) -> Option<Entry> {
        let file = self.cache.get(&recipe.key())?;
        let rest = file.strip_prefix(MAGIC)?;
        let (lossy, rest) = rest.split_first_chunk::<4>()?;
        let (len, packed) = rest.split_first_chunk::<8>()?;
        let len = usize::try_from(u64::from_le_bytes(*len)).ok()?;
        let bytes = miniz_oxide::inflate::decompress_to_vec_with_limit(packed, len).ok()?;
        let lossy = match u32::from_le_bytes(*lossy) {
            0 => None,
            format => Some(format),
        };
        (bytes.len() == len && (lossy.is_some() || len as u64 == recipe.total)).then_some(Entry { bytes, lossy })
    }

    /// Keeps `bytes` (the host's, in the recipe's footprints, or in BC7 if
    /// `lossy` names that format) for `recipe`.
    /// Returns the bytes the entry takes on disk.
    pub fn put(&self, recipe: &Recipe, bytes: &[u8], lossy: Option<u32>) -> anyhow::Result<usize> {
        // Level 1: these are mostly block-compressed already, so higher
        // levels save little and cost much.
        let packed = miniz_oxide::deflate::compress_to_vec(bytes, 1);
        let mut file = Vec::with_capacity(16 + packed.len());
        file.extend_from_slice(MAGIC);
        file.extend_from_slice(&lossy.unwrap_or(0).to_le_bytes());
        file.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        file.extend_from_slice(&packed);
        self.cache.put(&recipe.key(), &file)?;
        Ok(file.len())
    }

    /// Adds `recipe` to the `wanted` list once.
    pub fn want(&self, recipe: &Recipe) {
        let mut wanted = self.wanted.lock().unwrap_or_else(|e| e.into_inner());
        if !wanted.0.insert(recipe.key()) {
            return;
        }
        if wanted.1.is_none() {
            wanted.1 = std::fs::OpenOptions::new().create(true).append(true).open(self.dir().join(WANTED)).ok();
        }
        let encoded = recipe.encode();
        if let Some(file) = &mut wanted.1 {
            let mut record = (encoded.len() as u32).to_le_bytes().to_vec();
            record.extend_from_slice(&encoded);
            let _ = file.write_all(&record);
        }
    }

    /// The `wanted` list's recipes, once each.
    pub fn wanted(&self) -> Vec<Recipe> {
        let Ok(bytes) = std::fs::read(self.dir().join(WANTED)) else {
            return Vec::new();
        };
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut rest = &bytes[..];
        while let Some((len, tail)) = rest.split_first_chunk::<4>() {
            let Some((record, tail)) = tail.split_at_checked(u32::from_le_bytes(*len) as usize) else {
                break;
            };
            rest = tail;
            if let Some(recipe) = Recipe::decode(record)
                && seen.insert(recipe.key())
            {
                out.push(recipe);
            }
        }
        out
    }

    /// Makes `recipe`'s host bytes from its load's decoded bytes (`load`):
    /// the texture's tiled bytes from the recipe's place, detiled into the
    /// footprints. Refused if the edges are not the bytes title memory
    /// held, or the layout does not detile.
    pub fn build(recipe: &Recipe, load: &[u8]) -> Result<Vec<u8>, String> {
        let layout = Layout::new(&recipe.desc).map_err(|e| format!("layout: {e:?}"))?;
        let at = usize::try_from(recipe.at).map_err(|_| "offset")?;
        let tiled = load.get(at..at + layout.size as usize).ok_or("the load is shorter than the texture")?;
        for (a, b, hash) in &recipe.edges {
            let edge = tiled.get(*a as usize..*b as usize).ok_or("an edge past the texture")?;
            if blake3::hash(edge).as_bytes() != hash {
                return Err("title memory held other bytes than the file at an edge".into());
            }
        }
        let total = usize::try_from(recipe.total).map_err(|_| "size")?;
        let mut out = vec![0u8; total];
        for (i, (f, &rows)) in recipe.footprints.iter().zip(&recipe.rows).enumerate() {
            let (mip, slice) = (i as u32 % recipe.mips, i as u32 / recipe.mips);
            let pitch = f.pitch as usize;
            let len = crate::texture::subresource_len(f.offset, pitch, rows, f.depth, recipe.total);
            let linear = &mut out[f.offset as usize..f.offset as usize + len];
            layout
                .detile(tiled, mip, slice, linear, pitch, pitch * rows as usize)
                .map_err(|e| format!("mip {mip} slice {slice}: {e:?}"))?;
        }
        Ok(out)
    }
}

static STORE: OnceLock<Store> = OnceLock::new();
/// Uploads served from entries, and recipes met without one.
static HITS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);

/// Keeps detiled textures in `dir` from now on, for this process; `None`
/// if it cannot be opened (`VICTORY_TEXTURE_STORE=0`: not used).
pub fn use_texture_store(dir: PathBuf) -> Option<PathBuf> {
    if std::env::var("VICTORY_TEXTURE_STORE").is_ok_and(|v| v == "0") {
        return None;
    }
    match Store::open(dir) {
        Ok(store) => {
            let dir = store.dir().to_path_buf();
            tracing::info!(dir = %dir.display(), "texture store");
            let _ = STORE.set(store);
            Some(dir)
        }
        Err(e) => {
            tracing::warn!(error = %e, "no texture store");
            None
        }
    }
}

/// The process's store, if [`use_texture_store`] opened one.
pub(crate) fn store() -> Option<&'static Store> {
    STORE.get()
}

/// The entry for `recipe` from the process's store, counted; a miss adds
/// it to the `wanted` list. Lossy entries are not served yet (the host
/// texture would have to be made in their format).
pub(crate) fn fetch(recipe: &Recipe) -> Option<Vec<u8>> {
    let store = store()?;
    match store.get(recipe).filter(|e| e.lossy.is_none()) {
        Some(entry) => {
            HITS.fetch_add(1, Relaxed);
            Some(entry.bytes)
        }
        None => {
            MISSES.fetch_add(1, Relaxed);
            store.want(recipe);
            None
        }
    }
}

/// Why a texture's upload could not be one load's bytes (no recipe), in
/// [`UNFIT_NAMES`]' order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unfit {
    /// Its memory is not watched: the upload hashes it instead.
    Untracked,
    /// No page of it is left by a load (or filled from one) any more.
    NoLoadPage,
    /// A page inside it is in memory: written since its load, or loaded
    /// in part.
    WrittenInside,
    /// Its pages come from more than one load, or out of a load's order.
    SeveralLoads,
    /// It runs past its load's end.
    PastLoad,
}

const UNFIT_NAMES: [&str; 5] = ["memory not watched", "no load's page", "a page inside written", "several loads", "past its load"];
/// Uploads and bytes per [`Unfit`] since the start.
static UNFIT: [(AtomicU64, AtomicU64); 5] = [const { (AtomicU64::new(0), AtomicU64::new(0)) }; 5];

/// Counts an upload of `bytes` that could not come from the store.
pub(crate) fn unfit(why: Unfit, bytes: usize) {
    let (n, b) = &UNFIT[why as usize];
    n.fetch_add(1, Relaxed);
    b.fetch_add(bytes as u64, Relaxed);
}

/// Uploads not from the store by why, since the start.
pub fn unfit_line() -> String {
    let mut line = String::new();
    for (name, (n, b)) in UNFIT_NAMES.iter().zip(&UNFIT) {
        let (n, b) = (n.load(Relaxed), b.load(Relaxed));
        if n > 0 {
            line += &format!("{}{name} {n} ({:.0} MB)", if line.is_empty() { "" } else { ", " }, b as f64 / 1e6);
        }
    }
    line
}

/// Uploads served from the store and recipes met without an entry, since
/// the start.
pub fn counts() -> (u64, u64) {
    (HITS.load(Relaxed), MISSES.load(Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recipe() -> Recipe {
        Recipe {
            source: b"a file, 7 numbers".to_vec(),
            at: 4096,
            edges: vec![(0, 100, [7; 32])],
            desc: Desc {
                dimension: Dimension::Tex2d,
                width: 64,
                height: 32,
                depth: 1,
                mips: 2,
                element_bytes: 4,
                block: 1,
                samples: 1,
                swizzle: Swizzle::LINEAR,
            },
            format: 28,
            mips: 2,
            total: 9000,
            footprints: vec![
                Footprint { offset: 0, width: 64, height: 32, depth: 1, pitch: 256 },
                Footprint { offset: 8192, width: 32, height: 16, depth: 1, pitch: 256 },
            ],
            rows: vec![32, 16],
        }
    }

    #[test]
    fn a_recipe_reads_back_and_a_cut_one_does_not() {
        let r = recipe();
        let bytes = r.encode();
        assert_eq!(Recipe::decode(&bytes), Some(r));
        assert_eq!(Recipe::decode(&bytes[..bytes.len() - 1]), None);
        let mut longer = bytes.clone();
        longer.push(0);
        assert_eq!(Recipe::decode(&longer), None);
    }

    #[test]
    fn an_entry_reads_back_only_for_its_recipe() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let r = recipe();
        let bytes: Vec<u8> = (0..r.total).map(|i| (i % 251) as u8).collect();
        store.put(&r, &bytes, None).unwrap();
        assert_eq!(store.get(&r).map(|e| e.bytes), Some(bytes));
        let other = Recipe { at: 0, ..recipe() };
        assert!(store.get(&other).is_none());
    }

    #[test]
    fn the_wanted_list_holds_each_recipe_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.want(&recipe());
        store.want(&recipe());
        store.want(&Recipe { at: 0, ..recipe() });
        drop(store);
        let store = Store::open(dir.path()).unwrap();
        assert_eq!(store.wanted().len(), 2);
    }

    #[test]
    fn a_linear_texture_builds_its_rows_and_refuses_changed_edges() {
        let mut r = recipe();
        r.desc.mips = 1;
        r.mips = 1;
        r.footprints.truncate(1);
        r.rows.truncate(1);
        r.total = 256 * 31 + 64 * 4;
        let layout = Layout::new(&r.desc).unwrap();
        let mut load = vec![0u8; r.at as usize + layout.size as usize];
        for (i, b) in load.iter_mut().enumerate() {
            *b = (i % 253) as u8;
        }
        let tiled = &load[r.at as usize..];
        r.edges = vec![(0, 100, *blake3::hash(&tiled[..100]).as_bytes())];
        let built = Store::build(&r, &load).unwrap();
        let mut want = vec![0u8; r.total as usize];
        layout.detile(tiled, 0, 0, &mut want, 256, 256 * 32).unwrap();
        assert_eq!(built, want);
        r.edges[0].2 = [0; 32];
        assert!(Store::build(&r, &load).is_err());
    }
}
