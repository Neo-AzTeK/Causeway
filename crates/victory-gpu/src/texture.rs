//! Texture contents the title writes itself: streamed pages, layout-library copies, movie frames, glyph
//! atlases. Such a texture lives in console memory in its tiled layout;
//! before a submission samples its host copy, changed memory reaches the
//! host texture one of two ways. The GPU way (`crate::detile`): a list of
//! the runtime's, run before the one that samples, converts the tiled bytes
//! in a compute shader and copies them in; nothing is kept per texture.
//! The CPU way, for what that does not take: the memory is detiled into a
//! staging buffer the texture keeps, which each list that samples it copies
//! into the host texture.
//!
//! "Changed" means a page of the memory changed since the last detiling
//! ([`crate::watch`], which follows writes through every mapping of the
//! same physical pages) in the runtime's memory; elsewhere, a content hash
//! of the whole memory at every submission that samples it.
//!
//! shortcut: a change detiles the whole texture, not the pages written.
//! Textures read through descriptor tables are brought up to date, and for
//! shaders that index the heap themselves every texture with a resource
//! object the heap views (`crate::bindless`); textures the title placed in
//! memory itself are made for the heap by its texture queue, a share per
//! frame while video memory has room (`HostHeap::serve_textures`). Plane
//! 0 is uploaded (every mip and array slice), depth and stencil planes are
//! not.

use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::Direct3D12::*;

use crate::host::{HostList, host};
use crate::object::This;
use windows::core::Interface;

macro_rules! once {
    ($($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!($($arg)*));
    }};
}

/// A texture's upload state: how its memory reaches the host texture, and
/// what was last taken from it.
pub(crate) struct Staging {
    way: Way,
    /// The bytes of the host texture's subresources, laid out in a buffer.
    size: u64,
    footprints: Vec<D3D12_PLACED_SUBRESOURCE_FOOTPRINT>,
    rows: Vec<u32>,
    layout: victory_formats::texture::Layout,
    /// Mips per array slice.
    mips: u32,
    memory: *const u8,
    /// The host texture's format (`DXGI_FORMAT`), for store recipes.
    format: u32,
    /// The memory's pages changed since detiled (none: not the runtime's
    /// memory, hashed instead).
    tracked: Option<crate::watch::Tracked>,
    last: Mutex<Last>,
    /// Tiled bytes a worker read ahead of a submission ([`Staging::build`]),
    /// the GPU way's only.
    built: Mutex<Option<Built>>,
    /// A worker is reading, or has read what a submission has not taken
    /// yet: the texture is not quiet.
    has_built: std::sync::atomic::AtomicBool,
}

/// Bytes of a texture's tiled memory read ahead of a submission, per 64 KiB
/// page of the address space: the page, the offset in the texture of what
/// was read of it, and the bytes.
#[derive(Default)]
struct Built {
    pages: std::collections::BTreeMap<usize, (usize, Vec<u8>)>,
}

/// Bytes held by every [`Built`], which [`BUILT_CAP`] bounds.
static BUILT_BYTES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Past this many bytes held, workers read no more ahead: the submission
/// reads what it needs as before.
const BUILT_CAP: usize = 768 << 20;

impl Built {
    /// The byte ranges held, in the texture.
    fn ranges(&self) -> Vec<(usize, usize)> {
        let mut out: Vec<(usize, usize)> = Vec::new();
        for (a, bytes) in self.pages.values() {
            match out.last_mut() {
                Some(last) if last.1 == *a => last.1 += bytes.len(),
                _ => out.push((*a, a + bytes.len())),
            }
        }
        out
    }

    fn bytes(&self) -> usize {
        self.pages.values().map(|(_, b)| b.len()).sum()
    }

    /// Writes bytes `[a, b)` of the texture's tiled memory at `to + a`: from
    /// what was read, except where the memory changed since (`fresh`) or
    /// nothing was read, where it is read now from `memory`.
    ///
    /// # Safety
    /// `to` holds the texture's layout size of bytes.
    unsafe fn fill(&self, to: *mut u8, memory: *const u8, start: usize, (a, b): (usize, usize), fresh: &[(usize, usize)]) {
        let mut c = a;
        while c < b {
            let page = (start + c) / crate::watch::PAGE;
            let mut e = b.min((page + 1) * crate::watch::PAGE - start);
            let inside = fresh.iter().find(|&&(x, y)| x <= c && c < y).map(|&(_, y)| y);
            let held = match inside {
                Some(y) => {
                    e = e.min(y);
                    None
                }
                None => {
                    if let Some(x) = fresh.iter().map(|&(x, _)| x).filter(|&x| x > c).min() {
                        e = e.min(x);
                    }
                    self.pages.get(&page).filter(|(off, bytes)| *off <= c && c < off + bytes.len())
                }
            };
            // SAFETY: `c..e` lies inside the layout's bytes, which `to` holds.
            let at = unsafe { to.add(c) };
            match held {
                Some((off, bytes)) => {
                    e = e.min(off + bytes.len());
                    // SAFETY: `c - off..e - off` is inside `bytes`.
                    unsafe { std::ptr::copy_nonoverlapping(bytes[c - off..].as_ptr(), at, e - c) };
                }
                None => {
                    let from = memory.wrapping_add(c);
                    if !defer_copy(at, from, e - c) {
                        crate::host::copy_mapped(at, from, e - c, false);
                    }
                }
            }
            c = e;
        }
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if let Some(b) = self.built.get_mut().unwrap_or_else(|e| e.into_inner()).take() {
            BUILT_BYTES.fetch_sub(b.bytes(), std::sync::atomic::Ordering::Relaxed);
        }
        let read = self.last.get_mut().map_or(0, |l| l.read.capacity());
        let buffer = if matches!(self.way, Way::Cpu { .. }) {
            self.size as usize
        } else {
            0
        };
        crate::ledger::add(
            crate::ledger::Owner::TextureStaging,
            -((read + buffer) as i64),
        );
    }
}

enum Way {
    /// Converted by a shader (`crate::detile`).
    Gpu(crate::detile::Plan),
    /// Detiled by the CPU into this mapped upload buffer.
    Cpu {
        buffer: ID3D12Resource,
        data: *mut u8,
    },
}

/// A texture's tiled memory, changed since it was last taken.
enum Changed<'a> {
    /// Tracked memory, read through [`crate::host::copy_mapped`], with the
    /// byte ranges that changed (none: all may have).
    Mapped(*const u8, Option<Vec<(usize, usize)>>),
    /// Tracked memory a worker read when it was loaded ([`Built`]): the
    /// memory, the byte ranges that changed (none: all may have), those
    /// changed since the worker read (`fresh`, read again), and what it read.
    Built(*const u8, Option<Vec<(usize, usize)>>, Vec<(usize, usize)>, Built),
    /// Committed memory.
    Bytes(&'a [u8]),
    /// The host's bytes in the footprints' layout, from the store
    /// (`crate::store`): the memory is still one load's bytes.
    Stored(Vec<u8>),
}

/// What a texture's staging buffer holds: the hash of the memory detiled
/// (memory not tracked), with room to read tracked memory into.
#[derive(Default)]
struct Last {
    hash: Option<blake3::Hash>,
    read: Vec<u8>,
    /// A change was taken but did not reach the texture.
    retry: bool,
}

// SAFETY: the staging mapping is written only at submission, under
// `last`'s lock; the title memory is only read.
unsafe impl Send for Staging {}
// SAFETY: as above.
unsafe impl Sync for Staging {}

/// The subresources of a host texture that host copies and resolves wrote:
/// their contents are the host's, not title memory's, which stays as it
/// was (on the console the copy writes that memory). Bit `i` is subresource
/// `i`; a copy into subresource 64 or later, or into the whole texture,
/// sets every bit.
///
/// `recorded` when a list records the copy; `submitted` once that list is
/// submitted. An upload decided at submission leaves out only the submitted
/// ones: a list that samples the texture, recorded before a list that
/// copies into it and submitted after it, gets the copy's levels, not the
/// memory's; one submitted before the copy's list gets the memory. Levels
/// the title fills from memory beside them (a texture streamed bigger:
/// small levels copied on the card, large ones read into memory) are still
/// uploaded.
///
/// shortcut: once written, a subresource is never uploaded again, even if
/// the title later writes its memory.
#[derive(Default)]
pub(crate) struct HostWritten {
    recorded: std::sync::atomic::AtomicU64,
    submitted: std::sync::atomic::AtomicU64,
}

impl HostWritten {
    /// Whether any recorded copy or resolve wrote a subresource.
    pub(crate) fn any(&self) -> bool {
        self.recorded.load(std::sync::atomic::Ordering::Relaxed) != 0
    }

    fn mark(&self, bits: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        self.recorded.fetch_or(bits, Relaxed);
        self.submitted.fetch_or(bits, Relaxed);
    }
}

/// The bit of subresource `sub` in [`HostWritten`]; every bit for the
/// whole texture (`None`) or past the 64th.
fn written_bit(sub: Option<u32>) -> u64 {
    match sub {
        Some(s) if s < 64 => 1 << s,
        _ => u64::MAX,
    }
}

/// Whether subresource `i` is among `kept` ([`HostWritten`] bits).
pub(crate) fn is_kept(kept: u64, i: usize) -> bool {
    if i < 64 { kept & (1 << i) != 0 } else { kept == u64::MAX }
}

/// Whether `kept` covers every one of `count` subresources.
fn all_kept(kept: u64, count: usize) -> bool {
    (0..count.min(65)).all(|i| is_kept(kept, i))
}

/// A host texture that is the host's alone from the start (a target whose
/// host copy lost that use): every subresource, recorded and submitted.
pub(crate) fn host_written(resource: This) {
    if let Some(copy) = crate::resource::host_copy(resource) {
        copy.host_written.mark(u64::MAX);
    }
}

/// A copy or resolve `list` records writes subresource `sub` of `resource`
/// (`None`: all of it): recorded now, submitted when `list` is.
pub(crate) fn host_written_by(list: &HostList, resource: This, sub: Option<u32>) {
    use std::sync::atomic::Ordering::Relaxed;
    let Some(copy) = crate::resource::host_copy(resource) else {
        return;
    };
    let bits = written_bit(sub);
    copy.host_written.recorded.fetch_or(bits, Relaxed);
    let written = copy.host_written.clone();
    list.defer_host(move || {
        written.submitted.fetch_or(bits, Relaxed);
    });
}

/// The subresources of `resource` that host copies wrote: those of
/// submitted lists, or (`recorded`) of every recorded one.
fn host_kept(resource: This, recorded: bool) -> u64 {
    use std::sync::atomic::Ordering::Relaxed;
    crate::resource::host_copy(resource).map_or(0, |c| {
        if recorded { c.host_written.recorded.load(Relaxed) } else { c.host_written.submitted.load(Relaxed) }
    })
}

/// Whether `resource`'s host copy takes its contents from title memory:
/// a texture the host GPU does not render to or write.
pub(crate) fn title_written(texture: &ID3D12Resource) -> bool {
    const TARGET_DEPTH_UNORDERED: i32 = 0x7;
    // SAFETY: a live resource.
    unsafe { texture.GetDesc() }.Flags.0 & TARGET_DEPTH_UNORDERED == 0
}

/// Whether the resource behind `key` takes its contents from title memory
/// (so a native Vulkan sampled image must be re-filled when it changes).
pub(crate) fn title_written_key(key: usize) -> bool {
    crate::resource::host_resource(key as crate::object::This)
        .map(title_written)
        .unwrap_or(false)
}

/// Uploads of tracked texture memory since the last [`log_uploads`], per
/// texture memory: uploads, bytes of the texture, changed bytes, GPU way
/// (diagnostics): which textures are detiled again and again, and how much
/// of each changed.
#[cfg(feature = "diagnostics")]
type Uploaded = (u64, u64, u64, bool);
#[cfg(feature = "diagnostics")]
static UPLOADS: std::sync::Mutex<Option<std::collections::HashMap<usize, Uploaded>>> =
    std::sync::Mutex::new(None);

/// The GPU way's fills of upload buffers (diagnostics): from tracked
/// memory (`Changed::Mapped`) and from what a worker read ahead
/// (`Changed::Built`), microseconds and bytes.
#[cfg(feature = "diagnostics")]
static FILLS: [[std::sync::atomic::AtomicU64; 2]; 2] =
    [const { [const { std::sync::atomic::AtomicU64::new(0) }; 2] }; 2];

/// The fills from tracked memory by the way their copies went
/// (`host::take_copy_path`: one copy, through lazy reads, in pieces):
/// microseconds, bytes and ranges of each; then `watch::take_lazy_split`'s
/// pages summed over them; `host::take_holes` (diagnostics).
#[cfg(feature = "diagnostics")]
static FILL_PATHS: [std::sync::atomic::AtomicU64; 17] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 17];

/// Texture uploads that took a change since the last [`log_uploads`], per
/// way (the CPU detiles, the GPU does): microseconds, and bytes of title
/// memory read (diagnostics).
#[cfg(feature = "diagnostics")]
static WAYS: [[std::sync::atomic::AtomicU64; 2]; 2] =
    [const { [const { std::sync::atomic::AtomicU64::new(0) }; 2] }; 2];

/// Of tracked uploads, pages by who wrote them since the start
/// (`memclass::writers_of`, with `VICTORY_PROBE_CLASSES=1`), since the last
/// [`log_uploads`] (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
static WRITTEN_BY: [std::sync::atomic::AtomicU64; 8] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 8];

#[cfg(feature = "diagnostics")]
fn note_upload(memory: usize, size: usize, dirty: usize, gpu: bool, swizzle: u32) {
    #[cfg(windows)]
    for (n, pages) in WRITTEN_BY
        .iter()
        .zip(crate::memclass::writers_of(memory, size))
    {
        n.fetch_add(pages, std::sync::atomic::Ordering::Relaxed);
    }
    #[cfg(windows)]
    note_origin(memory, size, swizzle);
    let mut u = UPLOADS.lock().unwrap_or_else(|e| e.into_inner());
    let e = u
        .get_or_insert_with(Default::default)
        .entry(memory)
        .or_insert((0, 0, 0, gpu));
    e.0 += 1;
    e.1 += size as u64;
    e.2 += dirty as u64;
}

/// Where tracked uploads' bytes come from, since the start, with
/// `VICTORY_PROBE_CLASSES=1` (diagnostics; `docs/memory.md`,
/// "Textures built from loads"): pages a disk load left without bytes,
/// filled from one, or neither (by whether a section shows them and who
/// wrote them, [`crate::memclass::Writer`] bits); textures by their first
/// page's kind (the mip tail, at offset 0); bytes by swizzle mode.
#[cfg(all(windows, feature = "diagnostics"))]
#[derive(Default)]
struct Origins {
    lazy: u64,
    filled: u64,
    /// Pages of neither kind, `[in a section][writer bits]`.
    neither: [[u64; 8]; 2],
    first: [u64; 3],
    swizzle: std::collections::BTreeMap<u32, u64>,
}

#[cfg(all(windows, feature = "diagnostics"))]
static ORIGINS: std::sync::Mutex<Option<Origins>> = std::sync::Mutex::new(None);

#[cfg(all(windows, feature = "diagnostics"))]
fn note_origin(memory: usize, size: usize, swizzle: u32) {
    if !crate::memclass::wanted() || size == 0 {
        return;
    }
    let page = crate::watch::PAGE;
    let kinds = crate::watch::page_kinds(memory, size);
    let mut neither = [[0u64; 8]; 2];
    let first_page = memory / page;
    for (i, &k) in kinds.iter().enumerate() {
        if k == 0 {
            let at = (first_page + i) * page;
            let section = usize::from(crate::inplace::in_section(at as u64));
            let writers = crate::memclass::writers_of(at, 1);
            let mask = writers.iter().position(|&n| n > 0).unwrap_or(0);
            neither[section][mask] += 1;
        }
    }
    let mut o = ORIGINS.lock().unwrap_or_else(|e| e.into_inner());
    let o = o.get_or_insert_with(Origins::default);
    o.lazy += kinds.iter().filter(|&&k| k == 1).count() as u64;
    o.filled += kinds.iter().filter(|&&k| k == 2).count() as u64;
    for (a, b) in o.neither.iter_mut().flatten().zip(neither.iter().flatten()) {
        *a += b;
    }
    o.first[usize::from(kinds.first().copied().unwrap_or(0))] += 1;
    *o.swizzle.entry(swizzle).or_default() += size as u64;
}

/// The [`Origins`] line.
#[cfg(all(windows, feature = "diagnostics"))]
fn origins_line() -> Option<String> {
    let o = ORIGINS.lock().unwrap_or_else(|e| e.into_inner());
    let o = o.as_ref()?;
    let mb = |pages: u64| (pages * crate::watch::PAGE as u64) as f64 / 1e6;
    let neither: Vec<String> = (0..2)
        .flat_map(|s| (0..8).map(move |w| (s, w)))
        .filter(|&(s, w)| o.neither[s][w] > 0)
        .map(|(s, w)| {
            format!(
                "{} w{w} {:.0} MB",
                if s == 1 { "section" } else { "other" },
                mb(o.neither[s][w])
            )
        })
        .collect();
    let swizzle: Vec<String> = o
        .swizzle
        .iter()
        .map(|(m, b)| format!("{m}: {:.0} MB", *b as f64 / 1e6))
        .collect();
    Some(format!(
        "tracked texture uploads by origin since the start: pages lazy {:.0} MB, filled from a load {:.0} MB, neither: {}; \
         textures by first page: lazy {}, filled {}, neither {}; bytes by swizzle mode: {}",
        mb(o.lazy),
        mb(o.filled),
        neither.join(", "),
        o.first[1],
        o.first[2],
        o.first[0],
        swizzle.join(", ")
    ))
}

/// Logs and clears [`UPLOADS`]: textures uploaded, those more than once,
/// their MB and changed MB, and the five with the most MB (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn log_uploads() {
    let Some(u) = UPLOADS.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        return;
    };
    let mb = |b: u64| b as f64 / 1e6;
    let again = u.values().filter(|e| e.0 > 1).count();
    let (bytes, dirty) = u.values().fold((0, 0), |(a, b), e| (a + e.1, b + e.2));
    let mut top: Vec<(&usize, &Uploaded)> = u.iter().collect();
    top.sort_unstable_by_key(|(_, e)| std::cmp::Reverse(e.1));
    let top: Vec<String> = top
        .iter()
        .take(5)
        .map(|(m, e)| {
            format!(
                "{m:#x} {}x {:.1}/{:.1} MB{}",
                e.0,
                mb(e.2),
                mb(e.1),
                if e.3 { " gpu" } else { "" }
            )
        })
        .collect();
    tracing::info!(
        "tracked texture uploads since the last line: {} textures, {again} more than once, {:.0} MB detiled for {:.0} MB changed; most: {}",
        u.len(),
        mb(bytes),
        mb(dirty),
        top.join(", ")
    );
    use std::sync::atomic::Ordering::Relaxed;
    let [cpu, gpu] = [0, 1].map(|w| {
        (
            WAYS[w][0].swap(0, Relaxed) as f64 / 1e3,
            mb(WAYS[w][1].swap(0, Relaxed)),
        )
    });
    #[cfg(windows)]
    let by: Vec<String> = WRITTEN_BY
        .iter()
        .enumerate()
        .map(|(mask, n)| (mask, n.swap(0, Relaxed)))
        .filter(|&(_, n)| n > 0)
        .map(|(mask, n)| format!("w{mask} {:.0} MB", mb(n * crate::watch::PAGE as u64)))
        .collect();
    #[cfg(not(windows))]
    let by: Vec<String> = Vec::new();
    let records = crate::detile::take_records();
    let [(apart, apart_mb), (filled, filled_mb)] = crate::detile::take_sources();
    if apart + filled > 0 {
        tracing::info!(
            "GPU detiles since the last line: {apart} read title memory in place ({apart_mb:.0} MB), {filled} from an upload buffer filled ({filled_mb:.0} MB)"
        );
    }
    let fills = FILLS.each_ref().map(|f| (f[0].swap(0, Relaxed) as f64 / 1e3, mb(f[1].swap(0, Relaxed))));
    tracing::info!(
        "texture uploads by way since the last line: CPU detiled {:.0} ms {:.0} MB, GPU detiled {:.0} ms {:.0} MB (records {:.0} in {:.0} ms: getting buffers {:.0} ms, {:.0} made in {:.0} ms, filling {:.0} ms: tracked memory {:.0} ms {:.0} MB, read ahead {:.0} ms {:.0} MB); tracked uploads' pages by writer since the start (1 title code, 2 kernel, 4 GPU, 0 none seen; VICTORY_PROBE_CLASSES=1): {}",
        cpu.0,
        cpu.1,
        gpu.0,
        gpu.1,
        records[0],
        records[5],
        records[3],
        records[1],
        records[2],
        records[4],
        fills[0].0,
        fills[0].1,
        fills[1].0,
        fills[1].1,
        by.join(", ")
    );
    let p = FILL_PATHS.each_ref().map(|c| c.swap(0, Relaxed));
    let ms = |us: u64| us as f64 / 1e3;
    tracing::info!(
        "tracked memory fills by copy since the last line: one copy {:.0} ms {:.1} MB {} ranges, \
         through lazy reads {:.0} ms {:.1} MB {} ranges, in pieces {:.0} ms {:.1} MB {} ranges; \
         lazy-read pages: from their loads {} in {:.0} ms, filled first {} in {:.0} ms, \
         memory alone {} in {:.0} ms; zeroed as not committed {:.1} MB, {} failed pieces asked",
        ms(p[0]),
        mb(p[1]),
        p[2],
        ms(p[3]),
        mb(p[4]),
        p[5],
        ms(p[6]),
        mb(p[7]),
        p[8],
        p[10],
        ms(p[9]),
        p[12],
        ms(p[11]),
        p[14],
        ms(p[13]),
        mb(p[15]),
        p[16],
    );
    #[cfg(windows)]
    if let Some(line) = origins_line() {
        tracing::info!("{line}");
    }
}

/// Copies [`alias_copy`] recorded since the last frame-rate line.
pub(crate) static ALIAS_COPIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Records, once per list, the copy of `from`'s host texture into `to`'s:
/// two title textures at one memory that cannot share a host texture
/// (`resource::alias_source`: block-compressed against plain formats of
/// the same bytes, or a cast the host refused), `to` (a placed view's)
/// reading what the GPU wrote through `from`. Through a buffer, each
/// subresource with its own format, as many as have the same bytes per
/// row and rows in both; `to` no longer takes its contents from title
/// memory.
pub(crate) fn alias_copy(list: &HostList, from: This, to: This) {
    const COPY_DEST: u32 = 0x400;
    const COPY_SOURCE: u32 = 0x800;
    let (Some(a), Some(b), Some(host)) = (
        crate::resource::host_resource(from),
        crate::resource::host_resource(to),
        host(),
    ) else {
        return;
    };
    // An odd key: textures' own first uses are keyed by the host texture.
    if !list.first_use(to as usize | 1) {
        return;
    }
    // SAFETY: live resources.
    let (da, db) = unsafe { (a.GetDesc(), b.GetDesc()) };
    let count = |d: &D3D12_RESOURCE_DESC| {
        if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
            u32::from(d.MipLevels)
        } else {
            u32::from(d.MipLevels) * u32::from(d.DepthOrArraySize).max(1)
        }
    };
    let footprints = |d: &D3D12_RESOURCE_DESC, n: u32| {
        let mut f = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); n as usize];
        let mut rows = vec![0u32; n as usize];
        let mut total = 0;
        // SAFETY: outputs sized for `n` subresources.
        unsafe {
            host.device.GetCopyableFootprints(
                d,
                0,
                n,
                0,
                Some(f.as_mut_ptr()),
                Some(rows.as_mut_ptr()),
                None,
                Some(&mut total),
            );
        }
        (f, rows, total)
    };
    let (fa, ra, total) = footprints(&da, count(&da));
    let (fb, rb, _) = footprints(&db, count(&db));
    // Subresources in order while both have the same bytes there (mips of
    // a block-compressed texture past its last whole block do not).
    let n = (0..fa.len().min(fb.len()))
        .take_while(|&i| {
            let (x, y) = (fa[i], fb[i]);
            // Elements of one size too: a narrow texture and its wider
            // stand-in can share a row pitch.
            let size = |f: D3D12_PLACED_SUBRESOURCE_FOOTPRINT| {
                crate::resource::element(f.Footprint.Format.0 as u32).map(|e| e.0)
            };
            size(x) == size(y)
                && x.Offset == y.Offset
                && x.Footprint.RowPitch == y.Footprint.RowPitch
                && ra[i] == rb[i]
                && x.Footprint.Depth == y.Footprint.Depth
        })
        .count() as u32;
    if n == 0 {
        once!(
            ?da,
            ?db,
            "an aliased texture not copied: its layouts differ on the host"
        );
        return;
    }
    let Some(buffer) = host.default_buffer(total) else {
        return;
    };
    list.keep(&buffer);
    // shortcut: every subresource, though only the first `n` are copied.
    host_written_by(list, to, None);
    crate::list::ensure_state(list, from, COPY_SOURCE);
    crate::list::ensure_state(list, to, COPY_DEST);
    let place =
        |r: &ID3D12Resource, f: D3D12_PLACED_SUBRESOURCE_FOOTPRINT| D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the copy does not release.
            pResource: unsafe { std::mem::transmute_copy(r) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: f },
        };
    let sub = |r: &ID3D12Resource, i: u32| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as above.
        pResource: unsafe { std::mem::transmute_copy(r) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: i,
        },
    };
    let l = &list.list;
    // SAFETY: an open list; live resources in the states named.
    unsafe {
        for i in 0..n {
            l.CopyTextureRegion(&place(&buffer, fa[i as usize]), 0, 0, 0, &sub(a, i), None);
        }
        l.ResourceBarrier(&[crate::host::transition(
            &buffer,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        )]);
        for i in 0..n {
            l.CopyTextureRegion(&sub(b, i), 0, 0, 0, &place(&buffer, fb[i as usize]), None);
        }
    }
    ALIAS_COPIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    static LOGGED: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());
    let mut logged = LOGGED.lock().unwrap_or_else(|e| e.into_inner());
    if logged.len() < 64 && !logged.contains(&(from as usize, to as usize)) {
        logged.push((from as usize, to as usize));
        tracing::info!(from = ?from, to = ?to, a = da.Format.0, b = db.Format.0, w = da.Width, h = da.Height, subresources = n, "aliased texture copied");
    }
}

/// Records, once per list, the copy of `resource`'s staging buffer into
/// its host copy, and the detiling that refreshes the staging buffer at
/// submission if the memory changed. Leaves the texture in the copy
/// destination state.
pub(crate) fn upload(list: &HostList, resource: This, texture: &ID3D12Resource) {
    // Subresources host copies wrote keep the host's contents
    // ([`HostWritten`]). Once per list for each host texture, however many
    // title textures of its memory the list samples.
    let kept = host_kept(resource, false);
    if kept == u64::MAX || !list.first_use(texture.as_raw() as usize) {
        return;
    }
    let Some(staging) = staging(resource, texture) else {
        return;
    };
    if all_kept(kept, staging.footprints.len()) {
        return;
    }
    // The CPU way's buffer lives as long as `staging`, which the deferred
    // step below holds until the list is reset. It copies now, in the list:
    // it leaves out what copies recorded so far wrote.
    // shortcut: a copy into the texture recorded after this list and
    // submitted before it is overwritten by this list's copy (the GPU way
    // decides at submission and keeps it).
    record(list, resource, texture, &staging, host_kept(resource, true));
    // Once per submission however many of its lists sample the texture.
    list.defer_texture(staging, resource as usize);
}

/// At submission, for the textures the GPU detiles: records into `list`,
/// one of the runtime's that runs before the list sampling them, the
/// conversion of those whose memory changed. True if it recorded.
fn convert(list: &HostList, textures: &[(Arc<Staging>, usize)]) -> bool {
    const SHADER_RESOURCE: u32 = 0x40 | 0x80;
    let mut recorded = false;
    for (staging, resource) in textures {
        let resource = *resource as This;
        if all_kept(host_kept(resource, false), staging.footprints.len()) {
            continue;
        }
        let Some(texture) = crate::resource::host_resource(resource) else {
            continue;
        };
        if staging.convert(list, None, resource, texture) {
            crate::list::ensure_state(list, resource, SHADER_RESOURCE);
            recorded = true;
        }
    }
    recorded
}

/// The lists a submission's conversions are recorded in, one for each of
/// its lists that needs one. Kept from submission to submission; used by
/// one at a time until it has run: taken out of the pool and given back
/// when dropped, so a completion on another thread can drop it
/// (`VICTORY_ASYNC`). One submission prepares at a time, after the last one
/// completed (`Host::execute`), so the pool is full when taken.
pub(crate) struct ConversionLists {
    lists: Pool,
    used: usize,
}

/// The lists; a submission names only their D3D12 lists, so they may move.
pub(crate) struct Pool(Vec<HostList>);
// SAFETY: D3D12 objects are free-threaded; the lists are used by one
// submission at a time.
unsafe impl Send for Pool {}

static POOL: Mutex<Pool> = Mutex::new(Pool(Vec::new()));

impl ConversionLists {
    pub(crate) fn new() -> Self {
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        ConversionLists {
            lists: Pool(std::mem::take(&mut pool.0)),
            used: 0,
        }
    }

    /// A closed list that converts `textures`, if any changed.
    pub(crate) fn record(
        &mut self,
        host: &crate::host::Host,
        textures: Vec<(Arc<Staging>, usize)>,
    ) -> Option<&HostList> {
        if textures.is_empty() {
            return None;
        }
        if self.used == self.lists.0.len() {
            // Made open.
            self.lists.0.push(host.new_list().ok()?);
        }
        let list = &self.lists.0[self.used];
        if !convert(list, &textures) {
            // Still open and empty.
            return None;
        }
        self.used += 1;
        list.close();
        Some(list)
    }
}

/// Dropped once the submission has run: releases the buffers the
/// conversions used, leaving the lists open.
impl Drop for ConversionLists {
    fn drop(&mut self) {
        for list in &self.lists.0[..self.used] {
            list.reset();
        }
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        pool.0.append(&mut self.lists.0);
    }
}

/// For textures shaders reach through the heap itself, at submission
/// (`crate::bindless::uploads`): brings the staging buffer up to date and
/// records its copy into `list` only if the memory changed since (or was
/// never uploaded). True if it recorded; the texture is then in the copy
/// destination state.
pub(crate) fn upload_changed(
    list: &HostList,
    detiles: Option<&mut crate::copyqueue::Copies>,
    resource: This,
    texture: &ID3D12Resource,
) -> bool {
    let kept = host_kept(resource, false);
    if kept == u64::MAX {
        return false;
    }
    let Some(staging) = staging(resource, texture) else {
        return false;
    };
    if all_kept(kept, staging.footprints.len()) {
        return false;
    }
    if crate::switch::kept("a2") && staging.quiet() {
        return false;
    }
    if staging.on_gpu() {
        return staging.convert(list, detiles, resource, texture);
    }
    if !staging.refresh() {
        return false;
    }
    record_upload(list, resource, texture, &staging);
    true
}

#[cfg(test)]
thread_local! {
    /// Textures staged on this thread go the CPU way (tests of its paths).
    pub(crate) static CPU_WAY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

thread_local! {
    /// While [`Deferred`] lives: the GPU way's copies of title memory into
    /// upload buffers (to, from, bytes), left to run together.
    static DEFERRED: std::cell::RefCell<Option<Vec<(usize, usize, usize)>>> = const { std::cell::RefCell::new(None) };
}

/// Starts timing a fill's copy from tracked memory (diagnostics,
/// [`FILL_PATHS`]).
#[cfg(feature = "diagnostics")]
fn fill_path_start() -> std::time::Instant {
    crate::host::take_copy_path();
    crate::host::take_holes();
    crate::watch::take_lazy_split();
    std::time::Instant::now()
}

/// Adds a fill's copy of `len` bytes from tracked memory to [`FILL_PATHS`]
/// by the way it went.
#[cfg(feature = "diagnostics")]
fn fill_path_end(copying: std::time::Instant, len: usize) {
    use std::sync::atomic::Ordering::Relaxed;
    let path = usize::from(crate::host::take_copy_path());
    let f = &FILL_PATHS;
    f[path * 3].fetch_add(copying.elapsed().as_micros() as u64, Relaxed);
    f[path * 3 + 1].fetch_add(len as u64, Relaxed);
    f[path * 3 + 2].fetch_add(1, Relaxed);
    for (k, v) in crate::watch::take_lazy_split().into_iter().enumerate() {
        f[9 + k].fetch_add(v, Relaxed);
    }
    for (k, v) in crate::host::take_holes().into_iter().enumerate() {
        f[15 + k].fetch_add(v, Relaxed);
    }
}

/// Queues a copy of title memory into an upload buffer if a [`Deferred`]
/// lives on this thread; false if it is to be done now.
fn defer_copy(to: *mut u8, from: *const u8, len: usize) -> bool {
    DEFERRED
        .with_borrow_mut(|d| {
            d.as_mut()
                .map(|d| d.push((to as usize, from as usize, len)))
        })
        .is_some()
}

/// The GPU way's copies of title memory recorded while it lives, done
/// together on [`crate::pool`] by [`Deferred::run`] (spread uploads,
/// `bindless::uploads`): the buffers are read only once their submission
/// runs, and the title memory stays held by its heaps' locks until then.
pub(crate) struct Deferred(());

impl Deferred {
    pub(crate) fn new() -> Self {
        DEFERRED.set(Some(Vec::new()));
        Deferred(())
    }

    /// Does the copies queued; the count of them.
    pub(crate) fn run(self) -> usize {
        /// Long copies in pieces, so the pool shares them.
        const PIECE: usize = 256 << 10;
        let copies = DEFERRED.take().unwrap_or_default();
        let pieces: Vec<(usize, usize, usize)> = copies
            .iter()
            .flat_map(|&(to, from, len)| {
                (0..len)
                    .step_by(PIECE)
                    .map(move |o| (to + o, from + o, PIECE.min(len - o)))
            })
            .collect();
        crate::pool::for_each(pieces.len(), &|k| {
            let (to, from, len) = pieces[k];
            crate::host::copy_mapped(to as *mut u8, from as *const u8, len, false);
        });
        copies.len()
    }
}

/// Dropped without running (a panic): the copies are done here.
impl Drop for Deferred {
    fn drop(&mut self) {
        for (to, from, len) in DEFERRED.take().unwrap_or_default() {
            crate::host::copy_mapped(to as *mut u8, from as *const u8, len, false);
        }
    }
}

/// How [`upload_changed`] goes for a texture, split so the CPU way's
/// detiling can be spread (`VICTORY_SPREAD_UPLOADS`, `bindless::uploads`).
pub(crate) enum UploadWay {
    /// Nothing to do: `upload_changed` would return false at once.
    Nothing,
    /// The GPU way: `upload_changed` records the conversion.
    Gpu,
    /// The CPU way: `Staging::refresh`, then if it did, `record_upload`.
    Cpu(Arc<Staging>),
}

/// The way [`upload_changed`] takes for `resource`, without doing it.
pub(crate) fn upload_way(resource: This, texture: &ID3D12Resource) -> UploadWay {
    let kept = host_kept(resource, false);
    if kept == u64::MAX {
        return UploadWay::Nothing;
    }
    let Some(staging) = staging(resource, texture) else {
        return UploadWay::Nothing;
    };
    if all_kept(kept, staging.footprints.len()) {
        return UploadWay::Nothing;
    }
    if crate::switch::kept("a2") && staging.quiet() {
        return UploadWay::Nothing;
    }
    if staging.on_gpu() {
        return UploadWay::Gpu;
    }
    UploadWay::Cpu(staging)
}

/// Records the copy of a refreshed staging buffer into its texture.
pub(crate) fn record_upload(
    list: &HostList,
    resource: This,
    texture: &ID3D12Resource,
    staging: &Staging,
) {
    record(list, resource, texture, staging, host_kept(resource, false));
    if let Way::Cpu { buffer, .. } = &staging.way {
        list.keep(buffer);
    }
}

/// [`record_upload`] on the copy queue (`crate::copyqueue`): the copies go
/// into `copies`, and `list`, the upload list that runs after them, moves
/// the texture to the common state first (its prelude, at submission) and
/// keeps the buffer. False, recording nothing, for a texture the copy queue
/// cannot take: one with a writable twin, or the GPU way.
pub(crate) fn record_copy(
    copies: &mut crate::copyqueue::Copies,
    list: &HostList,
    resource: This,
    texture: &ID3D12Resource,
    staging: &Staging,
) -> bool {
    const COMMON: u32 = 0;
    let Way::Cpu { buffer, .. } = &staging.way else {
        return false;
    };
    let Some(copy) = crate::resource::host_copy(resource) else {
        return false;
    };
    if matches!(copy.twin.get(), Some(Some(_))) {
        return false;
    }
    crate::list::ensure_state(list, resource, COMMON);
    let kept = host_kept(resource, false);
    for (i, footprint) in staging.footprints.iter().enumerate() {
        if !is_kept(kept, i) {
            copy_region_on(copies.list(), texture, buffer, i, footprint);
        }
    }
    list.keep(buffer);
    true
}

/// Records the copy of every subresource of `staging` into `texture`,
/// moving it to the copy destination state first. Nothing for the GPU way,
/// which records at submission ([`convert`]).
fn record(list: &HostList, resource: This, texture: &ID3D12Resource, staging: &Staging, kept: u64) {
    const COPY_DEST: u32 = 0x400;
    let Way::Cpu { buffer, .. } = &staging.way else {
        return;
    };
    crate::list::ensure_state(list, resource, COPY_DEST);
    for (i, footprint) in staging.footprints.iter().enumerate() {
        if is_kept(kept, i) {
            continue;
        }
        #[cfg(feature = "diagnostics")]
        {
            let f = footprint.Footprint;
            // SAFETY: live resources.
            let (gpu, d) = unsafe { (buffer.GetGPUVirtualAddress(), texture.GetDesc()) };
            let len = u64::from(f.RowPitch) * u64::from(staging.rows[i]) * u64::from(f.Depth);
            list.note_read(
                || {
                    format!(
                        "texture upload {resource:?} ({}x{}x{} f{} mips {}) sub {i} of {} from staging {gpu:#x}+{:#x}: offset {:#x} {}x{}x{} pitch {}",
                        d.Width,
                        d.Height,
                        d.DepthOrArraySize,
                        d.Format.0,
                        d.MipLevels,
                        staging.footprints.len(),
                        staging.size,
                        footprint.Offset,
                        f.Width,
                        f.Height,
                        f.Depth,
                        f.RowPitch
                    )
                },
                (gpu + footprint.Offset, len),
            );
        }
        copy_region(list, texture, buffer, i, footprint);
    }
}

/// Records the copy of subresource `i` from `buffer`, laid out as
/// `footprint` says, into `texture` (in the copy destination state).
pub(crate) fn copy_region(
    list: &HostList,
    texture: &ID3D12Resource,
    buffer: &ID3D12Resource,
    i: usize,
    footprint: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
) {
    list.gpu_op();
    copy_region_on(&list.list, texture, buffer, i, footprint);
}

/// [`copy_region`] into any open list, a copy queue's included.
fn copy_region_on(
    list: &ID3D12GraphicsCommandList,
    texture: &ID3D12Resource,
    buffer: &ID3D12Resource,
    i: usize,
    footprint: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
) {
    let to = D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer the location never releases.
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: i as u32,
        },
    };
    let from = D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as above.
        pResource: unsafe { std::mem::transmute_copy(buffer) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: *footprint,
        },
    };
    // SAFETY: an open list; both locations name live resources.
    unsafe { list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
}

impl Staging {
    /// This state is about to be dropped: the textures it told of changes
    /// are looked at again, which makes the next one.
    pub(crate) fn relist(&self) {
        if let Some(t) = &self.tracked {
            t.relist();
        }
    }

    /// Detiles the texture memory into the staging buffer if it changed
    /// since the last time (and is mapped at all): whether it did.
    pub(crate) fn refresh(&self) -> bool {
        self.timed(|last| {
            self.take(last, |changed, read| {
                match changed {
                    // Read ahead for the GPU way only.
                    Changed::Built(..) => return false,
                    Changed::Mapped(memory, _) => {
                        let size = self.layout.size as usize;
                        let had = read.capacity();
                        read.resize(size, 0);
                        crate::ledger::add(
                            crate::ledger::Owner::TextureStaging,
                            (read.capacity() - had) as i64,
                        );
                        crate::host::copy_mapped(read.as_mut_ptr(), memory, size, false);
                        self.detile(read);
                    }
                    Changed::Bytes(tiled) => self.detile(tiled),
                    Changed::Stored(bytes) => {
                        let Way::Cpu { data, .. } = self.way else {
                            return false;
                        };
                        // SAFETY: the mapped staging buffer is `self.size`
                        // long, which the store checked the entry is.
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                bytes.as_ptr(),
                                data,
                                bytes.len().min(self.size as usize),
                            )
                        };
                    }
                }
                true
            })
        })
    }

    /// Whether [`Staging::take`] would find nothing: tracked memory with no
    /// page changed since it was taken, and no change left to retry. Asked
    /// first at every submission for every texture a heap views, without
    /// the timers and locks of the full path.
    fn quiet(&self) -> bool {
        let Some(t) = &self.tracked else {
            return false;
        };
        let start = self.memory as usize;
        // `has_built` after the pages: a worker sets it before it takes them.
        !t.any_changed(start, start + self.layout.size as usize)
            && !self.has_built.load(std::sync::atomic::Ordering::SeqCst)
            && !self.last.lock().unwrap_or_else(|e| e.into_inner()).retry
    }

    /// Reads the pages changed since taken into [`Staging::built`], for the
    /// next submission to detile on the GPU: whether it holds any. The GPU
    /// way only, without a store, and while less than [`BUILT_CAP`] is held.
    fn build(&self) -> bool {
        use std::sync::atomic::Ordering::{Relaxed, SeqCst};
        let (Way::Gpu(_), Some(t)) = (&self.way, &self.tracked) else {
            return false;
        };
        if crate::store::store().is_some() || BUILT_BYTES.load(Relaxed) >= BUILT_CAP {
            return false;
        }
        let (start, size) = (self.memory as usize, self.layout.size as usize);
        let last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        // Before the pages are taken: a submission asking whether the
        // texture is quiet sees one of the two.
        self.has_built.store(true, SeqCst);
        let changed = t.take(start, start + size);
        let mut built = self.built.lock().unwrap_or_else(|e| e.into_inner());
        let held = built.get_or_insert_with(Built::default);
        let before = held.bytes();
        for (mut a, e) in changed {
            while a < e {
                let end = e.min((a / crate::watch::PAGE + 1) * crate::watch::PAGE);
                let mut bytes = vec![0u8; end - a];
                crate::host::copy_mapped(bytes.as_mut_ptr(), a as *const u8, end - a, false);
                held.pages.insert(a / crate::watch::PAGE, (a - start, bytes));
                a = end;
            }
        }
        let now = held.bytes();
        BUILT_BYTES.fetch_add(now, Relaxed);
        BUILT_BYTES.fetch_sub(before, Relaxed);
        let any = now > 0;
        if !any {
            *built = None;
            self.has_built.store(false, SeqCst);
        }
        drop(last);
        any
    }

    pub(crate) fn on_gpu(&self) -> bool {
        matches!(self.way, Way::Gpu(_))
    }

    /// The GPU way: records the conversion of changed memory into `list`.
    fn convert(
        &self,
        list: &HostList,
        detiles: Option<&mut crate::copyqueue::Copies>,
        resource: This,
        texture: &ID3D12Resource,
    ) -> bool {
        let Way::Gpu(plan) = &self.way else {
            return false;
        };
        // A texture with a writable twin keeps the main queue: its states
        // are moved in pairs a compute queue cannot record.
        let twin = crate::resource::host_copy(resource).is_none_or(|c| matches!(c.twin.get(), Some(Some(_))));
        let mut detiles = detiles.filter(|_| !twin);
        // Decided at submission: what submitted copies wrote stays.
        let kept = host_kept(resource, false);
        self.timed(|last| {
            self.take(last, |changed, _| {
                let dirty = match &changed {
                    Changed::Mapped(_, dirty) | Changed::Built(_, dirty, ..) => dirty.as_deref(),
                    Changed::Bytes(_) => None,
                    Changed::Stored(bytes) => {
                        return crate::detile::Plan::upload_linear(
                            list,
                            resource,
                            texture,
                            &self.footprints,
                            bytes,
                            kept,
                        );
                    }
                };
                // Memory the card driver's pools or non-lazy sections show: read
                // where it lies, not filled into an upload buffer.
                let source = match &changed {
                    Changed::Mapped(memory, _) if crate::switch::kept("detile_in_place") => {
                        let (at, n) = (*memory as u64, plan.tiled() as u64);
                        crate::shadow::in_place_for_detile(at, n).map(|shadow| {
                            shadow.refresh(list, at, n);
                            shadow.gpu(at)
                        })
                    }
                    _ => None,
                };
                plan.record(
                    list,
                    resource,
                    texture,
                    &self.footprints,
                    dirty,
                    kept,
                    detiles.as_mut().map(|d| d.list()),
                    source,
                    |to, ranges| {
                        #[cfg(feature = "diagnostics")]
                        let filling = std::time::Instant::now();
                        #[cfg(feature = "diagnostics")]
                        let bytes: usize = ranges.iter().map(|&(a, b)| b - a).sum();
                        #[cfg(feature = "diagnostics")]
                        let kind = usize::from(matches!(changed, Changed::Built(..)));
                        for &(a, b) in ranges {
                            // SAFETY: inside the layout's bytes, which the
                            // buffer holds.
                            let to = unsafe { to.add(a) };
                            match &changed {
                                Changed::Built(memory, _, fresh, built) => {
                                    // SAFETY: `to` was offset by `a` above: fill from there.
                                    unsafe {
                                        built.fill(to.sub(a), *memory, *memory as usize, (a, b), fresh)
                                    }
                                }
                                Changed::Mapped(memory, _) => {
                                    let from = memory.wrapping_add(a);
                                    if !defer_copy(to, from, b - a) {
                                        #[cfg(feature = "diagnostics")]
                                        let copying = fill_path_start();
                                        crate::host::copy_mapped(to, from, b - a, false);
                                        #[cfg(feature = "diagnostics")]
                                        fill_path_end(copying, b - a);
                                    }
                                }
                                // Deferred as mapped memory is: the texture's
                                // own memory, held by its heaps' locks.
                                // SAFETY: as above.
                                Changed::Bytes(tiled) => unsafe {
                                    if !defer_copy(to, tiled[a..b].as_ptr(), b - a) {
                                        std::ptr::copy_nonoverlapping(
                                            tiled[a..b].as_ptr(),
                                            to,
                                            b - a,
                                        );
                                    }
                                },
                                // Uploaded as it is, above.
                                Changed::Stored(_) => {}
                            }
                        }
                        #[cfg(feature = "diagnostics")]
                        {
                            use std::sync::atomic::Ordering::Relaxed;
                            FILLS[kind][0].fetch_add(filling.elapsed().as_micros() as u64, Relaxed);
                            FILLS[kind][1].fetch_add(bytes as u64, Relaxed);
                        }
                    },
                )
            })
        })
    }

    fn timed(&self, work: impl FnOnce(&mut Last) -> (usize, bool)) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        // Prepared early (`crate::overlap`): memory the submission left
        // running writes is read once it is complete.
        let start = self.memory as usize;
        crate::overlap::pages(crate::overlap::Reason::Texture, start, start + self.layout.size as usize);
        let started = std::time::Instant::now();
        let (read, changed) = work(&mut self.last.lock().unwrap_or_else(|e| e.into_inner()));
        let preparing = &crate::host::PREPARING;
        let us = started.elapsed().as_micros() as u64;
        preparing[2].fetch_add(us, Relaxed);
        preparing[3].fetch_add(read as u64, Relaxed);
        #[cfg(feature = "diagnostics")]
        if changed {
            let way = usize::from(self.on_gpu());
            WAYS[way][0].fetch_add(us, Relaxed);
            WAYS[way][1].fetch_add(read as u64, Relaxed);
        }
        changed
    }

    /// Hands changed memory to `use_it` (with room to read it into), which
    /// says whether it took it. Returns the bytes of title memory read, and
    /// whether the change was taken.
    fn take(
        &self,
        last: &mut Last,
        use_it: impl FnOnce(Changed<'_>, &mut Vec<u8>) -> bool,
    ) -> (usize, bool) {
        let size = self.layout.size as usize;
        let start = self.memory as usize;
        if let Some(t) = &self.tracked {
            let changed = t.take(start, start + size);
            let built = self.built.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(b) = &built {
                BUILT_BYTES.fetch_sub(b.bytes(), std::sync::atomic::Ordering::Relaxed);
            }
            self.has_built.store(false, std::sync::atomic::Ordering::SeqCst);
            if changed.is_empty() && !last.retry && built.is_none() {
                return (0, false);
            }
            if let Some(bytes) = self.stored() {
                let taken = use_it(Changed::Stored(bytes), &mut last.read);
                last.retry = !taken;
                return (0, taken);
            }
            // Read through the copy, which stands unmapped pages: memory of
            // big pools is too slow to ask page by page.
            let fresh: Vec<(usize, usize)> = changed.iter().map(|&(a, b)| (a - start, b - start)).collect();
            let mut dirty: Option<Vec<(usize, usize)>> = (!last.retry).then(|| fresh.clone());
            if let (Some(d), Some(b)) = (&mut dirty, &built) {
                d.extend(b.ranges());
                d.sort_unstable();
            }
            #[cfg(feature = "diagnostics")]
            let dirty_bytes = dirty
                .as_ref()
                .map_or(size, |d| d.iter().map(|&(a, b)| b - a).sum());
            let changed = match built {
                Some(b) => Changed::Built(self.memory, dirty, fresh, b),
                None => Changed::Mapped(self.memory, dirty),
            };
            let taken = use_it(changed, &mut last.read);
            #[cfg(feature = "diagnostics")]
            if taken {
                note_upload(
                    start,
                    size,
                    dirty_bytes,
                    self.on_gpu(),
                    self.layout.desc.swizzle.0,
                );
            }
            last.retry = !taken;
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::TexWatched, size as u64);
            return (size, taken);
        }
        if !committed(self.memory, size) {
            #[cfg(feature = "diagnostics")]
            tracing::debug!(
                memory = ?self.memory,
                size,
                desc = ?self.layout.desc,
                "a sampled texture's memory is not committed"
            );
            return (0, false);
        }
        // SAFETY: committed memory of the texture's layout size.
        let tiled = unsafe { std::slice::from_raw_parts(self.memory, size) };
        let hash = blake3::hash(tiled);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::TexHashed, size as u64);
        if last.hash == Some(hash) {
            return (size, false);
        }
        crate::store::unfit(crate::store::Unfit::Untracked, size);
        let taken = use_it(Changed::Bytes(tiled), &mut last.read);
        last.hash = taken.then_some(hash);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::TexChanged, size as u64);
        (size, taken)
    }

    /// The host's bytes from the store (`crate::store`), if the memory is
    /// still disk loads' bytes and the store has their entry; a recipe
    /// without one goes to the store's `wanted` list.
    fn stored(&self) -> Option<Vec<u8>> {
        crate::store::store()?;
        let size = self.layout.size as usize;
        let unfit = |why| crate::store::unfit(why, size);
        let span = crate::watch::lazy_span(self.memory as usize, size)
            .map_err(unfit)
            .ok()?;
        let parts = span
            .iter()
            .map(|p| {
                Some(crate::store::Part {
                    from: p.from as u64,
                    to: p.to as u64,
                    source: p.load.key()?,
                    at: p.at as u64,
                })
            })
            .collect::<Option<Vec<_>>>();
        let Some(parts) = parts else {
            unfit(crate::store::Unfit::Unkeyed);
            return None;
        };
        let recipe = crate::store::Recipe {
            parts,
            desc: self.layout.desc,
            format: self.format,
            mips: self.mips,
            total: self.size,
            footprints: self
                .footprints
                .iter()
                .map(crate::store::Footprint::of)
                .collect(),
            rows: self.rows.clone(),
        };
        crate::store::fetch(&recipe)
    }

    /// Detiles `tiled` (the texture's memory) into the staging buffer.
    fn detile(&self, tiled: &[u8]) {
        let Way::Cpu { data, .. } = self.way else {
            return;
        };
        #[cfg(feature = "diagnostics")]
        if tiled.iter().all(|&b| b == 0) {
            tracing::debug!(
                memory = ?self.memory,
                desc = ?self.layout.desc,
                "a sampled texture's memory is all zero (not streamed yet, or a failed BCPack read)"
            );
        }
        for (i, (footprint, &rows)) in self.footprints.iter().zip(&self.rows).enumerate() {
            let (mip, slice) = (i as u32 % self.mips, i as u32 / self.mips);
            let f = footprint.Footprint;
            let pitch = f.RowPitch as usize;
            let len = subresource_len(footprint.Offset, pitch, rows, f.Depth, self.size);
            // SAFETY: `subresource_len` clamps `len` to `size - footprint.Offset`,
            // keeping the slice strictly inside the mapped staging buffer even
            // when GetCopyableFootprints does not pad the final row of the last
            // subresource.
            let linear =
                unsafe { std::slice::from_raw_parts_mut(data.add(footprint.Offset as usize), len) };
            if let Err(e) =
                self.layout
                    .detile(tiled, mip, slice, linear, pitch, pitch * rows as usize)
            {
                tracing::warn!(?e, mip, slice, "texture not detiled");
                return;
            }
        }
    }
}

/// Bytes available in the staging buffer for a subresource at `offset`.
/// D3D12's `GetCopyableFootprints` omits trailing row-pitch padding on the
/// final row of the final subresource, so `pitch * rows * depth` can exceed
/// `total - offset`.
pub(crate) fn subresource_len(
    offset: u64,
    pitch: usize,
    rows: u32,
    depth: u32,
    total: u64,
) -> usize {
    let padded = pitch
        .saturating_mul(rows as usize)
        .saturating_mul(depth as usize);
    let remaining = usize::try_from(total.saturating_sub(offset)).unwrap_or(usize::MAX);
    padded.min(remaining)
}

/// Whether `[at, at + len)` is committed, readable memory (streamed textures
/// may be unmapped until their pages arrive).
#[cfg_attr(feature = "diagnostics", track_caller)]
pub(crate) fn committed(at: *const u8, len: usize) -> bool {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualQuery,
    };
    #[cfg(feature = "diagnostics")]
    let asked = std::time::Instant::now();
    #[cfg(feature = "diagnostics")]
    let caller = std::panic::Location::caller();
    #[cfg(feature = "diagnostics")]
    let _timed = crate::copystat::OnDrop(move || {
        let ns = asked.elapsed().as_nanos() as u64;
        crate::copystat::part(crate::copystat::PART_QUERY_COMMITTED, ns);
        crate::copystat::commit_check(caller, ns);
    });
    let mut p = at as usize;
    let Some(end) = p.checked_add(len) else {
        return false;
    };
    while p < end {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        let n = unsafe { VirtualQuery(p as *const _, &mut info, size_of_val(&info)) };
        let unreadable = info.Protect == 0 || info.Protect & (PAGE_NOACCESS | PAGE_GUARD) != 0;
        if n == 0 || info.State != MEM_COMMIT || unreadable {
            return false;
        }
        let next = (info.BaseAddress as usize).saturating_add(info.RegionSize);
        if next <= p {
            return false;
        }
        p = next;
    }
    true
}

/// The staging state of a title texture's host texture, made on first use
/// (one for all title textures of its memory).
fn staging(resource: This, texture: &ID3D12Resource) -> Option<Arc<Staging>> {
    let copy = crate::resource::host_copy(resource)?;
    let mut held = copy.staging.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = held.as_ref() {
        // Made for another title texture of the memory: this one hears of
        // changes too (the first may be in no heap, or released).
        if let Some(t) = &s.tracked {
            t.notify_as(resource as usize);
        }
        return Some(s.clone());
    }
    let (memory, desc) = crate::resource::texture_memory(resource)?;
    let Some(layout) = crate::resource::texture_layout(&desc).map(|t| t.planes[0].layout.clone())
    else {
        once!(
            ?desc,
            "texture contents without a console layout not uploaded"
        );
        return None;
    };
    if layout.desc.swizzle.xor() {
        once!(?desc, "texture contents in an XOR mode not uploaded");
        return None;
    }
    let host = host()?;
    // SAFETY: a live resource.
    let d = unsafe { texture.GetDesc() };
    let count = if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
        u32::from(d.MipLevels)
    } else {
        u32::from(d.MipLevels) * u32::from(d.DepthOrArraySize)
    };
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); count as usize];
    let mut rows = vec![0u32; count as usize];
    let mut total = 0;
    // SAFETY: outputs for `count` subresources.
    unsafe {
        host.device.GetCopyableFootprints(
            &d,
            0,
            count,
            0,
            Some(footprints.as_mut_ptr()),
            Some(rows.as_mut_ptr()),
            None,
            Some(&mut total),
        );
    }
    let mips = u32::from(d.MipLevels);
    #[cfg(test)]
    let cpu = CPU_WAY.get();
    #[cfg(not(test))]
    let cpu = false;
    let plan = if cpu {
        None
    } else {
        crate::detile::Plan::new(&layout, &footprints, &rows, mips, total)
    };
    let way = match plan {
        Some(plan) => Way::Gpu(plan),
        None => {
            let (buffer, data) = host.upload_buffer(total)?;
            crate::host::name(&buffer, || {
                format!(
                    "staging of {resource:?} {}x{}x{} f{}",
                    d.Width, d.Height, d.DepthOrArraySize, d.Format.0
                )
            });
            crate::ledger::add(crate::ledger::Owner::TextureStaging, total as i64);
            Way::Cpu { buffer, data }
        }
    };
    tracing::debug!(?desc, total, "texture contents uploaded from title memory");
    #[cfg(feature = "diagnostics")]
    crate::levels::count("first upload", memory, &layout, copy.bytes());
    let layout_size = layout.size as usize;
    let tracked = crate::watch::track(memory as usize, layout_size, true);
    if let Some(t) = &tracked {
        t.notify_as(resource as usize);
    }
    let s = Arc::new(Staging {
        way,
        size: total,
        footprints,
        rows,
        layout,
        mips,
        memory,
        format: d.Format.0 as u32,
        tracked,
        last: Mutex::default(),
        built: Mutex::default(),
        has_built: std::sync::atomic::AtomicBool::new(false),
    });
    *held = Some(s.clone());
    STAGED.lock().unwrap_or_else(|e| e.into_inner()).insert(resource as usize, Arc::downgrade(&s));
    STAGED_AT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert((memory as usize, resource as usize), layout_size);
    Some(s)
}

/// The ready list (`docs/memory.md`, "A submission drains a ready
/// list"): the textures (title resource addresses) that may have something
/// to take, put there by events: a page of their memory marked changed
/// (`crate::watch`), a first view of them in a heap, a change left to retry.
/// A submission looks at those only, so its work follows what changed, not
/// how many textures its heaps view.
static READY: Mutex<std::collections::BTreeSet<usize>> =
    Mutex::new(std::collections::BTreeSet::new());

#[cfg(test)]
thread_local! {
    /// What this thread marked ready (tests: the list itself is shared with
    /// submissions of other tests).
    pub(crate) static MARKED: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// `texture` may have something to take, by an event (its memory changed,
/// it was viewed): a worker reads what changed ahead of the submission
/// ([`Staging::build`]).
pub(crate) fn mark_ready(texture: usize) {
    keep_ready(texture);
    if !crate::switch::kept("build") {
        return;
    }
    let (queue, wake) = &BUILD;
    queue.lock().unwrap_or_else(|e| e.into_inner()).insert(texture);
    wake.notify_one();
    BUILDER.get_or_init(|| {
        std::thread::Builder::new()
            .name("victory-build".into())
            .spawn(builder)
            .ok()
    });
}

/// `texture` stays on the ready list: no event, nothing for the worker.
pub(crate) fn keep_ready(texture: usize) {
    #[cfg(test)]
    MARKED.with_borrow_mut(|m| m.push(texture));
    READY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(texture);
}

/// The staging state of each texture a submission made one for, by the
/// title resource's address: what the worker may reach.
static STAGED: Mutex<std::collections::BTreeMap<usize, std::sync::Weak<Staging>>> =
    Mutex::new(std::collections::BTreeMap::new());

/// Where the staged textures' memory lies: (address, title resource) and
/// its size, to find the textures a load covers.
static STAGED_AT: Mutex<std::collections::BTreeMap<(usize, usize), usize>> =
    Mutex::new(std::collections::BTreeMap::new());

/// A disk load finished into title memory `[at, at + len)`: the staged
/// textures it overlaps are read ahead now by the worker (`builder`), so the
/// load's pages are decoded once, when it is done, not when drawn.
pub fn loaded(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    let end = at.saturating_add(len);
    let hit: Vec<usize> = {
        let mut staged = STAGED_AT.lock().unwrap_or_else(|e| e.into_inner());
        let alive = STAGED.lock().unwrap_or_else(|e| e.into_inner());
        let (mut dead, mut hit) = (Vec::new(), Vec::new());
        for (&(from, key), &size) in staged.range(..(end, 0)) {
            if from.saturating_add(size) <= at {
                continue;
            }
            match alive.get(&key).and_then(std::sync::Weak::upgrade) {
                Some(s) if s.memory as usize == from => hit.push(key),
                // Gone or placed elsewhere now: leaves the index when seen.
                _ => dead.push((from, key)),
            }
        }
        for d in dead {
            staged.remove(&d);
        }
        hit
    };
    for key in hit {
        mark_ready(key);
    }
}

/// The textures the worker is to look at, and its wake-up.
static BUILD: (Mutex<std::collections::BTreeSet<usize>>, std::sync::Condvar) =
    (Mutex::new(std::collections::BTreeSet::new()), std::sync::Condvar::new());
static BUILDER: std::sync::OnceLock<Option<std::thread::JoinHandle<()>>> = std::sync::OnceLock::new();

/// Built when loaded (`docs/memory.md`): the worker reads the tiled
/// bytes that changed (a finished load's pages are decoded here, once, not
/// when a submission first reads them) while the title and the GPU go on,
/// and the submission only has the GPU detile them.
fn builder() {
    let (queue, wake) = &BUILD;
    loop {
        let wanted = {
            let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
            while q.is_empty() {
                q = wake.wait(q).unwrap_or_else(|e| e.into_inner());
            }
            std::mem::take(&mut *q)
        };
        for r in wanted {
            // Not through the title's resource, which it may have released:
            // the staging states a submission made, held weakly.
            let staging = {
                let mut staged = STAGED.lock().unwrap_or_else(|e| e.into_inner());
                match staged.get(&r).map(std::sync::Weak::upgrade) {
                    Some(Some(s)) => Some(s),
                    Some(None) => {
                        staged.remove(&r);
                        None
                    }
                    None => None,
                }
            };
            if let Some(s) = staging
                && s.build()
            {
                keep_ready(r);
            }
        }
    }
}

/// The ready textures now. They stay listed until [`unready`]: submissions
/// of other threads (tests run several) look at their own heaps' textures.
pub(crate) fn ready_now() -> std::collections::BTreeSet<usize> {
    READY.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// `texture` is about to be looked at: off the list until an event lists it.
pub(crate) fn unready(texture: usize) {
    READY.lock().unwrap_or_else(|e| e.into_inner()).remove(&texture);
}

/// Whether `resource` stays on the ready list after a look at it: its
/// memory is not tracked (nothing tells of a change, so each submission
/// looks), or a change is left (a partly taken page, a retry), or it has no
/// staging yet though it takes title memory.
pub(crate) fn needs_look(resource: This) -> bool {
    let Some(copy) = crate::resource::host_copy(resource) else {
        return false;
    };
    let held = copy.staging.lock().unwrap_or_else(|e| e.into_inner());
    match held.as_ref() {
        Some(s) => s.tracked.is_none() || !s.quiet(),
        // No staging yet: its subresources are not counted; a texture
        // host copies wrote whole is the host's.
        None => copy.host_written.submitted.load(std::sync::atomic::Ordering::Relaxed) != u64::MAX,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a worker read ahead is used where the memory has not changed
    /// since, the memory itself where it has or nothing was read.
    #[test]
    fn built_bytes_fill_only_what_is_unchanged() {
        const PAGE: usize = crate::watch::PAGE;
        let memory = vec![1u8; 3 * PAGE];
        let start = memory.as_ptr() as usize;
        let first = start / PAGE;
        let read = (first + 1) * PAGE - start;
        let mut built = Built::default();
        built.pages.insert(first, (0, vec![7u8; read]));
        assert_eq!(built.ranges(), [(0, read)]);
        let mut to = vec![0u8; 2 * PAGE];
        // SAFETY: `to` holds the 2 * PAGE bytes filled.
        unsafe { built.fill(to.as_mut_ptr(), memory.as_ptr(), start, (0, 2 * PAGE), &[(0, 8), (read - 4, read + 4)]) };
        assert!(to[..8].iter().all(|&b| b == 1), "changed since: from memory");
        assert!(to[8..read - 4].iter().all(|&b| b == 7), "unchanged: as read");
        assert!(to[read - 4..].iter().all(|&b| b == 1), "changed, and beyond what was read");
    }

    #[test]
    fn subresource_len_stays_inside_staging_total() {
        // A 4x4 RGBA8 texture has RowPitch=256, rows=4, last_row=16 -> total=784.
        // Padded size (1024) must be clamped to 784 so from_raw_parts_mut stays in bounds.
        assert_eq!(subresource_len(0, 256, 4, 1, 784), 784);
        assert_eq!(subresource_len(512, 256, 4, 1, 784), 272);
        assert_eq!(subresource_len(0, 256, 4, 1, 2048), 1024);
    }

    #[test]
    fn committed_rejects_overflow_and_noaccess_pages() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc,
            VirtualFree,
        };
        assert!(!committed(usize::MAX as *const u8, 16));
        // SAFETY: reserving and committing one private page for the test, freed below.
        let noaccess = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                4096,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_NOACCESS,
            )
        };
        assert!(!noaccess.is_null());
        assert!(!committed(noaccess.cast::<u8>(), 4096));
        // SAFETY: freeing the allocation above.
        unsafe { VirtualFree(noaccess, 0, MEM_RELEASE) };

        // Negative control: a readable committed page still passes.
        // SAFETY: reserving and committing one private page for the test, freed below.
        let rw = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                4096,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            )
        };
        assert!(!rw.is_null());
        assert!(committed(rw.cast::<u8>(), 4096));
        // SAFETY: freeing the allocation above.
        unsafe { VirtualFree(rw, 0, MEM_RELEASE) };
    }
}
