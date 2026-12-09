//! Title memory at raw GPU addresses (the contract is `victory_shader::emit`'s "Title memory").
//! Translated shaders that read or write memory at addresses they compute
//! look each address up in a page table: per 64 KiB page below 2^40, the
//! heap index of the raw views (an SRV and a UAV) of the host copy holding
//! the page (`crate::shadow`), with a bit set where writes are dropped, and
//! the low dword of that copy's title address. The copies are the ones draws and dispatches use through views,
//! so what one shader writes through a view another reads at its address,
//! within a submission too.
//!
//! Each view heap has one page table, which every list using title memory
//! with that heap bound reads, and each host copy has those views in
//! slots of the heap kept for it while it lives ([`HostHeap::memory_views`], past
//! the per-draw dynamic slots). At each submission with such a list the
//! table is rewritten if copies came or went since, and every copy it names
//! is brought up to date (page by page, as every refresh; once per
//! submission until a step writes title memory). Shaders mark the pages
//! they write in their list's bitmap; after the submission each marked page
//! goes back into title memory ([`crate::shadow::Shadow::copy_back_page`])
//! and the bitmap is cleared.
//!
//! Cost per submission with such a list: one change check of every host
//! copy (the refresh), copies of the pages the title wrote, a compare of
//! each 64 KiB page shaders wrote, and the table's rewrite when copies came
//! or went (two views per new copy); per list a bitmap of 256 KiB in video
//! memory and its readback buffer, copied and zeroed by the GPU.
//!
//! Shaders write in-place copies where they are, as the console GPU writes
//! title memory ([`writes_in_place`]), and pages of section views the
//! runtime mapped that no copy holds are named at their place in a buffer
//! over the whole section ([`crate::inplace::shown`]), as the console's
//! page table names physical pages ([`shows_sections`]).
//! Memory no copy holds reads 0 and takes no writes (null views,
//! bounds-checked); shaders mark such pages (or 256 MiB regions with no
//! block) in the bitmap and [`log_frame`] counts them. A missed page the
//! title has committed gets a copy (of the run of missed pages it is in)
//! before the next submission's table
//! ([`cover_missed`]), a missed region a block of its own, so that its
//! next miss names the page: a frame or two late, as textures shaders pick
//! by index (`docs/memory.md`, principle 5).
//! A page the title has not committed (an unmapped part of its
//! reservations, or no allocation) withholds nothing: the console GPU
//! reads and writes unmapped pages without faulting, as the null view
//! does (reads zero, writes dropped). Committed memory that is not the
//! title's (our stacks, heaps, the host's own buffers:
//! [`crate::watch::is_title_memory`]) counts as not committed: the console
//! has nothing there.
//! shortcut: a page found not committed, or that no copy could be made
//! of, is not asked about again for a copy; a page given one is, once that
//! copy is gone.
//! Where a view's copy holds the whole page too (made by then or later),
//! the page is that copy's: views do not find the missed pages' one, and
//! passes of a list see each other's writes only in the same copy.
//! shortcut: a missed pages' copy keeps its views and its refreshes when
//! every page of it is another's.
//! shortcut: a page two copies share without either holding all of it is
//! the larger one's.
//! shortcut: a table names copies in at most [`CAPACITY`] 256 MiB regions;
//! past that, the smallest copies read as missing (logged once).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use victory_shader::emit::MEMORY_DROPS_WRITES;

use crate::descriptor::host::{HostHeap, RAW_VIEW_LIMIT};
use crate::host::HostList;
use crate::shadow::Shadow;

/// The name of the buffer where shaders mark the title memory pages they
/// write: work that binds it writes title memory by the title's addresses,
/// which no view names.
pub const MARKS_NAME: &str = "title memory written pages";

/// Pages per level-2 block: 4096 pages of 64 KiB, 256 MiB.
const BLOCK: usize = 4096;
/// Level-1 entries: 2^40 bytes in 256 MiB blocks.
const LEVEL1: usize = 4096;
/// Level-2 blocks a table has room for besides the null one: copies in 512
/// distinct 256 MiB regions (the world's ~4,100 copies use a few dozen).
const CAPACITY: usize = 512;
/// The key of our own view heap ([`heap`]) among the title's.
pub(crate) const OURS: usize = usize::MAX;

/// A list's use of title memory with a view heap bound.
pub(crate) struct Map {
    /// The heap's page table's host GPU address (the root SRV).
    pub(crate) table: u64,
    /// The list's page bitmap's host GPU address (the root UAV).
    pub(crate) dirty: u64,
    /// Ranges that go back byte for byte instead (root UAVs, see
    /// [`Map::precise`]).
    precise: Arc<Mutex<Vec<(u64, u64)>>>,
    /// With [`miss_probe`] on: a bitmap of each program the list ran with
    /// this table, bound in place of the list's.
    #[cfg(feature = "diagnostics")]
    split: Arc<Mutex<Vec<(String, crate::host::MarkBits)>>>,
}

/// Where the records of [`store_probe`] start: past the bits of a bitmap.
const PROBE_AT: usize = ((CAPACITY + 1) * BLOCK / 8).next_multiple_of(256);

/// Bytes of a bitmap of written and missed pages; with stores probed
/// ([`store_probe`]), of every one, as root views have no bounds.
fn mark_bytes() -> u64 {
    let records = if store_probe_programs().is_empty() && place_probe_programs().is_empty() && loop_probe_programs().is_none() {
        0
    } else {
        victory_shader::emit::STORE_PROBE_BYTES
    };
    PROBE_AT as u64 + u64::from(records)
}

/// The programs of `VICTORY_PROBE_STORES` (diagnostics), which needs
/// `VICTORY_PROBE_MISSES=1`: their records are read from their own bitmaps.
fn store_probe_programs() -> &'static [String] {
    static PROGRAMS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    PROGRAMS.get_or_init(|| {
        let named = std::env::var("VICTORY_PROBE_STORES").ok().filter(|_| cfg!(feature = "diagnostics"));
        let named = named.filter(|_| std::env::var("VICTORY_PROBE_MISSES").is_ok_and(|v| v == "1"));
        named.map_or_else(Vec::new, |s| s.split(',').map(|h| h.trim().to_ascii_lowercase()).collect())
    })
}

/// The programs of `VICTORY_PROBE_LOOPS=all` or `=<hash>[,<hash>...]`
/// (diagnostics, with `VICTORY_PROBE_MISSES=1`) whose compute loops are
/// counted: `Some(vec![])` is every program.
fn loop_probe_programs() -> Option<&'static [String]> {
    static PROGRAMS: std::sync::OnceLock<Option<Vec<String>>> = std::sync::OnceLock::new();
    PROGRAMS
        .get_or_init(|| {
            let named = std::env::var("VICTORY_PROBE_LOOPS").ok().filter(|_| cfg!(feature = "diagnostics"));
            let named = named.filter(|_| std::env::var("VICTORY_PROBE_MISSES").is_ok_and(|v| v == "1"));
            named.map(|s| {
                if s.trim().eq_ignore_ascii_case("all") {
                    Vec::new()
                } else {
                    s.split(',').map(|h| h.trim().to_ascii_lowercase()).collect()
                }
            })
        })
        .as_deref()
}

/// The programs of `VICTORY_PROBE_PLACES=<hash>:<place>[:<place>…][,…]`
/// (diagnostics, with `VICTORY_PROBE_MISSES=1`), each with up to four
/// instruction places (hexadecimal byte offsets) where its groups' first
/// thread leaves a record.
fn place_probe_programs() -> &'static [(String, [u32; 4])] {
    static PROGRAMS: std::sync::OnceLock<Vec<(String, [u32; 4])>> = std::sync::OnceLock::new();
    PROGRAMS.get_or_init(|| {
        let named = std::env::var("VICTORY_PROBE_PLACES").ok().filter(|_| cfg!(feature = "diagnostics"));
        let named = named.filter(|_| std::env::var("VICTORY_PROBE_MISSES").is_ok_and(|v| v == "1"));
        let Some(named) = named else { return Vec::new() };
        named
            .split(',')
            .filter_map(|p| {
                let mut parts = p.trim().split(':');
                let hash = parts.next()?.to_ascii_lowercase();
                let mut places = [u32::MAX; 4];
                for (slot, x) in places.iter_mut().zip(parts) {
                    *slot = u32::from_str_radix(x.trim().trim_start_matches("0x"), 16).ok()?;
                }
                Some((hash, places))
            })
            .collect()
    })
}

/// For a container `VICTORY_PROBE_STORES` or `VICTORY_PROBE_PLACES` names:
/// where and what its translation records
/// (`victory_shader::emit::Options::store_probe`).
pub(crate) fn store_probe(container: &[u8]) -> Option<victory_shader::emit::StoreProbe> {
    let (stores, places) = (store_probe_programs(), place_probe_programs());
    let loops = loop_probe_programs();
    if stores.is_empty() && places.is_empty() && loops.is_none() {
        return None;
    }
    let hash = blake3::hash(container).to_hex();
    let hash = &hash[..16];
    let probe = victory_shader::emit::StoreProbe {
        at: PROBE_AT as u32,
        stores: stores.iter().any(|p| p == hash),
        places: places.iter().find(|(p, _)| p == hash).map_or([u32::MAX; 4], |p| p.1),
        loops: loops.is_some_and(|l| l.is_empty() || l.iter().any(|p| p == hash)),
    };
    (probe.stores || probe.places[0] != u32::MAX || probe.loops).then_some(probe)
}

#[cfg(feature = "diagnostics")]
impl Map {
    /// The bitmap address a dispatch of `program` binds: its own with
    /// [`miss_probe`] on (made on first use, read after each submission
    /// and merged into the list's), else the list's.
    pub(crate) fn program_dirty(&self, list: &HostList, program: &str) -> u64 {
        if !miss_probe::on() {
            return self.dirty;
        }
        let mut split = self.split.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, bits)) = split.iter().find(|(p, _)| p == program) {
            // SAFETY: a live buffer.
            return unsafe { bits.gpu.GetGPUVirtualAddress() };
        }
        let Some(bits) = crate::host::host().and_then(|h| h.mark_bits(mark_bytes())) else {
            return self.dirty;
        };
        list.read_marks(&bits);
        // SAFETY: a live buffer.
        let at = unsafe { bits.gpu.GetGPUVirtualAddress() };
        split.push((program.to_owned(), bits));
        at
    }
}

/// Probe (diagnostics, `VICTORY_PROBE_MISSES=1`): which programs' lists miss
/// pages, split into pages the title committed and pages it did not, to
/// find where wrong addresses come from (problem `memory-misses`). Per
/// program: lists that ran it, those that missed pages, those that missed
/// pages the title never committed or a 256 MiB region; lists that ran it
/// alone keep the first few uncommitted addresses.
#[cfg(feature = "diagnostics")]
pub(crate) mod miss_probe {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::{Mutex, OnceLock};

    pub(crate) fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var("VICTORY_PROBE_MISSES").is_ok_and(|v| v == "1"))
    }

    /// What [`super::withheld`] answers whatever a list missed: yes with
    /// `VICTORY_PROBE_WITHHOLD_ALL=1`, else no with
    /// `VICTORY_PROBE_WITHHOLD_NONE=1`.
    pub(crate) fn forced() -> Option<bool> {
        static FORCED: OnceLock<Option<bool>> = OnceLock::new();
        let on = |name| std::env::var(name).is_ok_and(|v| v == "1");
        *FORCED.get_or_init(|| {
            if on("VICTORY_PROBE_WITHHOLD_ALL") {
                Some(true)
            } else {
                on("VICTORY_PROBE_WITHHOLD_NONE").then_some(false)
            }
        })
    }



    #[derive(Default)]
    struct Tally {
        lists: u64,
        missed: u64,
        uncommitted: u64,
        regions: u64,
        pages_committed: u64,
        pages_uncommitted: u64,
        alone: Vec<u64>,
    }

    static TALLY: Mutex<BTreeMap<String, Tally>> = Mutex::new(BTreeMap::new());

    /// Each program's own bitmap after a run: its misses counted, its
    /// marks merged into the list's `marks` and cleared (a second call
    /// finds nothing).
    pub(super) fn merge(split: &Mutex<Vec<(String, crate::host::MarkBits)>>, marks: &mut [u32], l: &super::Layout) {
        for (program, bits) in split.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            // SAFETY: mapped as the list's bitmap, as long.
            let own = unsafe { std::slice::from_raw_parts_mut(bits.data as *mut u32, marks.len()) };
            far_stores(program, bits);
            if own.iter().all(|&w| w == 0) {
                continue;
            }
            let m = super::Missed::of(own, l);
            note_in_place(program, own, l);
            for (w, mark) in own.iter_mut().enumerate() {
                marks[w] |= std::mem::take(mark);
            }
            let mut pages = m.committed;
            pages.extend(m.uncommitted);
            note(program, &pages, m.regions.len());
        }
    }

    /// `VICTORY_PROBE_LOOPS`: logs when `program` has a lane that went round
    /// a loop more often than before (`most`, over 255), or lanes stopped by
    /// a loop's limit for the first time and each time their number doubles.
    fn loops_noted(program: &str, cut: u32, most: u32) {
        if cut == 0 && most <= victory_shader::emit::LOOP_PROBE_FROM {
            return;
        }
        static SEEN: Mutex<BTreeMap<String, (u32, u64)>> = Mutex::new(BTreeMap::new());
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let e = seen.entry(program.to_owned()).or_default();
        let (was_most, was_cut) = *e;
        e.0 = e.0.max(most);
        e.1 += u64::from(cut);
        if most > was_most || (cut > 0 && (was_cut == 0 || e.1 >= was_cut * 2)) {
            tracing::info!(program, most = e.0, lanes_stopped = e.1, "loops (probe)");
        }
    }

    /// Logs the far stores `program` recorded in this run and clears them
    /// ([`super::store_probe`]): per run, at most [`FAR_LINES`] lines, one
    /// per different store (its place and the address it is added to).
    fn far_stores(program: &str, bits: &crate::host::MarkBits) {
        use victory_shader::emit::{STORE_PROBE_BYTES, STORE_PROBE_RECORD};
        /// Lines per program's run.
        const FAR_LINES: usize = 24;
        if bits.bytes < super::PROBE_AT as u64 + u64::from(STORE_PROBE_BYTES) {
            return;
        }
        let words = STORE_PROBE_BYTES as usize / 4;
        // SAFETY: the bitmap's mapped readback holds the records too (its
        // length was checked), and the run is over.
        let all = unsafe { std::slice::from_raw_parts_mut((bits.data + super::PROBE_AT) as *mut u32, words) };
        let asked = std::mem::take(&mut all[0]) as usize;
        let cut = std::mem::take(&mut all[victory_shader::emit::LOOP_PROBE_CUT as usize]);
        let most = std::mem::take(&mut all[victory_shader::emit::LOOP_PROBE_MAX as usize]);
        loops_noted(program, cut, most);
        let reached: [u32; 4] = std::array::from_fn(|k| std::mem::take(&mut all[1 + k]));
        if asked == 0 {
            return;
        }
        if reached.iter().any(|&n| n > 0) {
            tracing::info!(program, ?reached, "places reached, groups per listed place (probe)");
        }
        let record = STORE_PROBE_RECORD as usize / 4;
        let kept = asked.min(words / record - 1);
        let mut seen: BTreeMap<(u32, u64), (usize, [u32; 8])> = BTreeMap::new();
        // Places ([`victory_shader::emit::PLACE_RECORD`]): groups per place,
        // and per place the different operand pairs (at most 8 kept).
        type Operands = BTreeMap<(u32, u32), usize>;
        let mut places: BTreeMap<u32, (usize, Operands)> = BTreeMap::new();
        let mut more: BTreeMap<u32, BTreeMap<(u32, u32), usize>> = BTreeMap::new();
        for r in all[record..].chunks_exact(record).take(kept) {
            let r: [u32; 8] = std::array::from_fn(|k| r[k]);
            if r[1] == victory_shader::emit::PLACE_RECORD {
                let e = places.entry(r[0]).or_default();
                e.0 += 1;
                if e.1.len() < 8 || e.1.contains_key(&(r[2], r[3])) {
                    *e.1.entry((r[2], r[3])).or_default() += 1;
                }
                let m = more.entry(r[0]).or_default();
                if m.len() < 8 || m.contains_key(&(r[6], r[7])) {
                    *m.entry((r[6], r[7])).or_default() += 1;
                }
                continue;
            }
            let base = u64::from(r[3]) << 32 | u64::from(r[2]);
            seen.entry((r[0], base)).or_insert((0, r)).0 += 1;
        }
        for (place, (groups, operands)) in &places {
            let operands: Vec<String> = operands
                .iter()
                .map(|(&(a, b), n)| format!("{n}x ({a:#x} {:e}, {b:#x} {:e})", f32::from_bits(a), f32::from_bits(b)))
                .collect();
            let later: Vec<String> = more
                .get(place)
                .into_iter()
                .flatten()
                .map(|(&(a, b), n)| format!("{n}x ({a:#x}, {b:#x})"))
                .collect();
            tracing::info!(
                program,
                asked,
                place = format_args!("{place:#x}"),
                groups,
                operands = operands.join("; "),
                third_fourth = later.join("; "),
                "place reached (probe)"
            );
        }
        for (&(place, base), &(times, r)) in seen.iter().take(FAR_LINES) {
            tracing::info!(
                program,
                asked,
                place = format_args!("{place:#x}"),
                base = format_args!("{base:#x}"),
                offset = format_args!("{:#x}", r[1]),
                address = format_args!("{:#x}", base + u64::from(r[1])),
                times,
                group = r[4],
                thread = r[5],
                "far store (probe)"
            );
        }
    }

    /// Each page `program`'s marks `own` show written through an in-place
    /// copy goes into the write trail under the program's name (withheld
    /// or not: such writes land at once where they are let through), so a
    /// crash report tells which program wrote a page it reads.
    fn note_in_place(program: &str, own: &[u32], l: &super::Layout) {
        static NAMES: Mutex<BTreeMap<String, &'static str>> = Mutex::new(BTreeMap::new());
        let what = *NAMES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(program.to_owned())
            .or_insert_with(|| Box::leak(format!("written in place by {program} (page table)").into_boxed_str()));
        for (w, &mark) in own.iter().enumerate() {
            let mut bits = mark;
            while bits != 0 {
                let entry = w * 32 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let (block, page) = (entry / super::BLOCK, entry % super::BLOCK);
                let Some(&l1) = l.blocks.get(block).filter(|_| block != 0) else { continue };
                match l.owner.get(entry).copied().flatten() {
                    Some(super::Holder::Copy(k)) if l.copies.get(k).is_some_and(|c| !c.is_in_place()) => {
                        host_copy_written(l1 << 28 | page << 16, program);
                    }
                    Some(super::Holder::Copy(k)) => {
                        if let Some(copy) = l.copies.get(k).filter(|c| c.is_in_place()) {
                            let at = l1 << 28 | page << 16;
                            if !bytes_written(at as u64, entry, l, what) {
                                crate::trail::wrote(at, 1 << 16, what, Some(copy.range()));
                            }
                        }
                    }
                    Some(super::Holder::Shown) => {
                        let at = l1 << 28 | page << 16;
                        if !bytes_written(at as u64, entry, l, what) {
                            crate::trail::wrote(at, 1 << 16, what, None);
                        }
                    }
                    None => {}
                }
            }
        }
    }

    /// Programs whose page-table writes marked each page of a host copy, the
    /// latest few, with when: a copy-back that puts bytes beside a pointer
    /// into code names them (`crate::trail::copied_back`).
    static HOST_WRITERS: Mutex<Option<std::collections::HashMap<usize, Vec<Wrote>>>> = Mutex::new(None);

    /// When a program marked a page, and the program.
    type Wrote = (std::time::Instant, std::sync::Arc<str>);

    /// Programs kept per page, and pages at most (then all are forgotten).
    const WRITERS_KEPT: usize = 4;
    const WRITER_PAGES: usize = 1 << 16;

    fn host_copy_written(at: usize, program: &str) {
        let mut g = HOST_WRITERS.lock().unwrap_or_else(|e| e.into_inner());
        let map = g.get_or_insert_with(Default::default);
        if map.len() >= WRITER_PAGES {
            map.clear();
        }
        let v = map.entry(at).or_default();
        let now = std::time::Instant::now();
        if let Some(last) = v.last_mut().filter(|(_, p)| &**p == program) {
            last.0 = now;
            return;
        }
        if v.len() >= WRITERS_KEPT {
            v.remove(0);
        }
        v.push((now, program.into()));
    }

    /// The programs that wrote host-copy page `page` through the page table
    /// last, newest first, with how long ago; empty where none is known or
    /// another thread holds the list.
    pub(crate) fn host_copy_writers(page: usize) -> String {
        let Ok(g) = HOST_WRITERS.try_lock() else {
            return String::new();
        };
        let now = std::time::Instant::now();
        g.as_ref()
            .and_then(|m| m.get(&page))
            .map(|v| {
                v.iter()
                    .rev()
                    .map(|(t, p)| format!("{p} {:.1}s ago", now.duration_since(*t).as_secs_f64()))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default()
    }

    /// Section pages written in place last, that the title also shows at
    /// another address (a CPU object there sees what the GPU writes), by
    /// title address: their bytes are kept before each submission
    /// ([`snapshot`]), so a write names the bytes it changed, not the page.
    static WATCHED: Mutex<Watched> = Mutex::new(Watched { pages: BTreeMap::new(), by_age: BTreeMap::new(), next: 0, full: false });

    /// [`WATCHED`] pages by when they were last written in place: the
    /// oldest goes when full (the first ones filled it at world entry, and
    /// pages written later went unwatched).
    struct Watched {
        pages: BTreeMap<u64, u64>,
        by_age: BTreeMap<u64, u64>,
        next: u64,
        full: bool,
    }

    impl Watched {
        /// Notes `at` written now; true when it was not watched before.
        fn written(&mut self, at: u64) -> bool {
            let new = match self.pages.insert(at, self.next) {
                Some(old) => {
                    self.by_age.remove(&old);
                    false
                }
                None => true,
            };
            self.by_age.insert(self.next, at);
            self.next += 1;
            if self.pages.len() > WATCHED_PAGES
                && let Some((_, oldest)) = self.by_age.pop_first()
            {
                self.pages.remove(&oldest);
                BEFORE.lock().unwrap_or_else(|e| e.into_inner()).remove(&oldest);
                if !self.full {
                    self.full = true;
                    tracing::info!(pages = WATCHED_PAGES, "watched pages full: the oldest written go first (probe)");
                }
            }
            new
        }
    }

    /// Bytes of [`WATCHED`] pages before the submission (or the last list
    /// that changed them), by title address.
    static BEFORE: Mutex<BTreeMap<u64, Vec<u8>>> = Mutex::new(BTreeMap::new());

    /// Pages kept at most (64 MiB).
    const WATCHED_PAGES: usize = 1024;

    /// Before a submission's lists run with table `l`: the bytes of every
    /// [`WATCHED`] page it names in a section, read through our own view.
    pub(super) fn snapshot(l: &super::Layout) {
        if !on() || !super::writes_in_place() {
            return;
        }
        let watched: Vec<u64> = WATCHED.lock().unwrap_or_else(|e| e.into_inner()).pages.keys().copied().collect();
        let mut before = BEFORE.lock().unwrap_or_else(|e| e.into_inner());
        before.clear();
        for at in watched {
            let Some(entry) = entry_of(l, at) else { continue };
            let Some((section, offset)) = section_of(l, entry, at) else { continue };
            if let Some(bytes) = crate::inplace::section_page(section, offset) {
                before.insert(at, bytes);
            }
        }
    }

    /// The section and offset of title page `at` (entry `entry` of `l`):
    /// where the table shows it, or, for a page an in-place copy holds,
    /// where the runtime mapped it.
    fn section_of(l: &super::Layout, entry: usize, at: u64) -> Option<(usize, u64)> {
        if let Some(&place) = l.places.get(&entry) {
            return Some(place);
        }
        let (base, _, section, offset) = crate::inplace::view_at(at)?;
        Some((section, offset + (at - base)))
    }

    /// The table entry of title page `at` in `l`.
    fn entry_of(l: &super::Layout, at: u64) -> Option<usize> {
        let block = l.blocks.iter().skip(1).position(|&b| b as u64 == at >> 28)? + 1;
        Some(block * super::BLOCK + (at >> 16 & 0xFFF) as usize)
    }

    /// A list wrote section page `at` (entry `entry` of `l`, shown there or
    /// held by an in-place copy) in place: the
    /// byte runs it changed since [`snapshot`] go into the trail as `what`
    /// (true), and the page is watched from now on if the title shows it
    /// elsewhere. False where its bytes were not kept.
    fn bytes_written(at: u64, entry: usize, l: &super::Layout, what: &'static str) -> bool {
        let Some((section, offset)) = section_of(l, entry, at) else { return false };
        let elsewhere = crate::inplace::shown_elsewhere(at);
        if elsewhere {
            let mut w = WATCHED.lock().unwrap_or_else(|e| e.into_inner());
            if w.written(at) && w.pages.len().is_power_of_two() && !w.full {
                tracing::info!(pages = w.pages.len(), "pages written in place that the title shows elsewhere, watched byte by byte (probe)");
            }
        }
        let mut before = BEFORE.lock().unwrap_or_else(|e| e.into_inner());
        let Some(old) = before.get_mut(&at) else { return false };
        let Some(now) = crate::inplace::section_page(section, offset) else { return false };
        let mut runs = 0;
        let mut k = 0;
        while k < now.len() && runs < 32 {
            if now[k] == old[k] {
                k += 1;
                continue;
            }
            let from = k;
            while k < now.len() && now[k] != old[k] {
                k += 1;
            }
            crate::trail::wrote(at as usize + from, k - from, what, None);
            if elsewhere {
                beside_code(at + from as u64, old, &now, from, k, what);
            }
            runs += 1;
        }
        *old = now;
        true
    }

    /// Bytes around a changed run looked at for a pointer into code.
    const BESIDE: usize = 64;

    /// A shader changed bytes `from..to` of the page at `at - from` (`old`
    /// before, `now` after) that the title also shows elsewhere: when a
    /// word within [`BESIDE`] bytes held a pointer into a loaded image (a
    /// CPU object's table of functions), the write likely reached a CPU
    /// object, which the title's own GPU work does not do. Logged (at most
    /// 64 lines) with the bytes before and after.
    fn beside_code(at: u64, old: &[u8], now: &[u8], from: usize, to: usize, what: &str) {
        use std::sync::atomic::{AtomicU32, Ordering};
        static LINES: AtomicU32 = AtomicU32::new(0);
        if LINES.load(Ordering::Relaxed) >= 64 {
            return;
        }
        let lo = from.saturating_sub(BESIDE) & !7;
        let hi = (to + BESIDE).min(old.len()) & !7;
        let word = |w: usize| u64::from_le_bytes(old[w..w + 8].try_into().unwrap_or_default());
        let Some(code) = (lo..hi).step_by(8).find(|&w| crate::trail::in_image(word(w))) else {
            return;
        };
        if LINES.fetch_add(1, Ordering::Relaxed) >= 64 {
            return;
        }
        let shown = |b: &[u8]| b.iter().take(16).map(|x| format!("{x:02x}")).collect::<String>();
        tracing::warn!(
            address = format_args!("{at:#x}"),
            len = to - from,
            before = shown(&old[from..to]),
            after = shown(&now[from..to]),
            code_word = format_args!("{:+#x}", code as i64 - from as i64),
            "{what}: a store beside a pointer into code (a CPU object?) (probe)"
        );
        // How the page came to be shown at both addresses: what each shows
        // and when it was mapped there (the first lines only).
        if LINES.load(Ordering::Relaxed) <= 8 {
            let page = at / 0x10000 * 0x10000;
            let elsewhere: Vec<String> = crate::watch::try_shown_elsewhere(page as usize)
                .unwrap_or_default()
                .into_iter()
                .map(|o| format!("{o:#x}: {}", crate::inplace::physical(o as u64).unwrap_or_default()))
                .collect();
            tracing::warn!(
                page = format_args!("{page:#x}"),
                here = crate::inplace::physical(page).unwrap_or_default(),
                elsewhere = elsewhere.join(" | "),
                "a store beside a pointer into code: the page's mappings (probe)"
            );
        }
    }

    /// Dispatches of `program` in one list missed `pages` (title
    /// addresses) and `regions` 256 MiB regions.
    pub(crate) fn note(program: &str, pages: &[u64], regions: usize) {
        note_all(&BTreeSet::from([program.to_owned()]), pages, regions);
    }

    /// A list that ran `programs` missed `pages` and `regions`.
    fn note_all(programs: &BTreeSet<String>, pages: &[u64], regions: usize) {
        let (mut committed, mut not, mut first) = (0, 0, Vec::new());
        for &at in pages {
            if super::committed(at) {
                committed += 1;
                describe_committed(program_name(programs), at);
            } else {
                not += 1;
                if first.len() < 4 {
                    first.push(at);
                }
                describe(program_name(programs), at);
            }
        }
        let mut t = TALLY.lock().unwrap_or_else(|e| e.into_inner());
        for p in programs {
            let e = t.entry(p.clone()).or_default();
            e.lists += 1;
            e.missed += u64::from(committed + not + regions > 0);
            e.uncommitted += u64::from(not + regions > 0);
            e.regions += regions as u64;
            e.pages_committed += committed as u64;
            e.pages_uncommitted += not as u64;
            if programs.len() == 1 && e.alone.len() < 8 {
                e.alone.extend(first.iter().take(8 - e.alone.len()));
            }
        }
    }

    fn program_name(programs: &BTreeSet<String>) -> &str {
        programs.iter().next().map_or("?", String::as_str)
    }

    /// Allocations (or free ranges) already described.
    static DESCRIBED: Mutex<BTreeSet<u64>> = Mutex::new(BTreeSet::new());

    /// Logs once per allocation (free memory: per 256 MiB) what the address
    /// space holds at `at`, a page shaders missed that is not committed:
    /// the title's reservation, or no allocation (a wrong address).
    fn describe(program: &str, at: u64) {
        use windows_sys::Win32::System::Memory::{MEM_FREE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, VirtualQuery};
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: a query of our own address space into a local.
        let got = unsafe { VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
        let key = if got == 0 || info.State == MEM_FREE { at >> 28 << 28 } else { info.AllocationBase as u64 };
        let mut d = DESCRIBED.lock().unwrap_or_else(|e| e.into_inner());
        if d.len() >= 64 || !d.insert(key) {
            return;
        }
        let state = match info.State {
            _ if got == 0 => "unknown",
            MEM_FREE => "free",
            MEM_RESERVE => "reserved",
            _ => "committed",
        };
        tracing::info!(
            "misses (probe): {program} reached {at:#x}, not committed: {state}, allocation {:#x}, region {:#x}+{:#x}, type {:#x}, protect {:#x}",
            info.AllocationBase as u64,
            info.BaseAddress as u64,
            info.RegionSize,
            info.Type,
            info.AllocationProtect
        );
    }

    /// Committed allocations (by base; section views by view) described.
    static DESCRIBED_COMMITTED: Mutex<BTreeSet<u64>> = Mutex::new(BTreeSet::new());

    /// Logs once per allocation (section view: per view) what holds `at`, a
    /// committed page shaders missed: the address-space region, the section
    /// view the runtime mapped there, and the title buffer and copies over
    /// it ([`crate::shadow::holder`]), so the memory every list must reach
    /// before it runs is known.
    fn describe_committed(program: &str, at: u64) {
        use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: a query of our own address space into a local.
        let got = unsafe { VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
        let view = crate::inplace::view_at(at);
        let key = view.map_or(if got == 0 { at >> 16 << 16 } else { info.AllocationBase as u64 }, |v| v.0);
        let mut d = DESCRIBED_COMMITTED.lock().unwrap_or_else(|e| e.into_inner());
        if d.len() >= 96 || !d.insert(key) {
            return;
        }
        drop(d);
        let view = view.map_or("none".to_owned(), |(b, n, s, o)| format!("{b:#x}+{n:#x} (section {s} at {o:#x})"));
        tracing::info!(
            "misses (probe): {program} reached {at:#x}, committed: allocation {:#x}, region {:#x}+{:#x}, type {:#x}, protect {:#x}; section view {view}; holds: {}",
            info.AllocationBase as u64,
            info.BaseAddress as u64,
            info.RegionSize,
            info.Type,
            info.Protect,
            crate::shadow::holder(at)
        );
    }

    /// Logs the tally since the start, programs whose lists missed first.
    pub(crate) fn log() {
        if !on() {
            return;
        }
        let t = TALLY.lock().unwrap_or_else(|e| e.into_inner());
        let mut rows: Vec<_> = t.iter().collect();
        rows.sort_by(|a, b| b.1.uncommitted.cmp(&a.1.uncommitted).then(b.1.missed.cmp(&a.1.missed)));
        for (p, e) in rows.iter().take(24) {
            let alone: Vec<String> = e.alone.iter().map(|a| format!("{a:#x}")).collect();
            tracing::info!(
                "misses (probe): {p}: {} lists, {} missed, {} uncommitted or region; pages {} committed, {} not, {} regions; alone: {}",
                e.lists,
                e.missed,
                e.uncommitted,
                e.pages_committed,
                e.pages_uncommitted,
                e.regions,
                alone.join(" ")
            );
        }
    }

    #[cfg(test)]
    mod tests {
        /// Code and a table of functions are in an image; heap data, a
        /// float in a high half and small numbers are not.
        #[test]
        fn pointers_into_code_are_told_from_data() {
            assert!(crate::trail::in_image(crate::trail::in_image as fn(u64) -> bool as usize as u64));
            let heap = Box::new(0u64);
            assert!(!crate::trail::in_image(&*heap as *const u64 as u64));
            assert!(!crate::trail::in_image(0x4409_8000_0000_0123));
            assert!(!crate::trail::in_image(0x0000_ec75_0000_0000_u64 >> 32));
        }
    }
}

impl Map {
    /// Shaders write `[address, address + len)` through a root UAV, which
    /// goes back by its bytes before and after the run
    /// ([`Shadow::gpu_writes`]): the marked pages it touches are left to
    /// that. A whole page from the copy would put back what it held at
    /// the submission over what the title (or DirectStorage, through
    /// physical pages no watch sees) wrote there since.
    /// shortcut: a marked page partly in such a range loses what shaders
    /// wrote in its other part.
    pub(crate) fn precise(&self, address: u64, len: u64) {
        self.precise
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((address, len));
    }
}

/// What a page-table entry names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Holder {
    /// Copy k of the table's.
    Copy(usize),
    /// The page at its place in a section the title maps it from
    /// ([`crate::inplace::shown`]): title memory itself.
    Shown,
}

/// What a heap's page table names: the copies, the level-1 index of each
/// block (block 0 is the null one), and what each entry names.
#[derive(Default)]
struct Layout {
    copies: Vec<Arc<Shadow>>,
    blocks: Vec<usize>,
    owner: Vec<Option<Holder>>,
    /// Entries naming a section page: entry → (section, offset in it).
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    places: HashMap<usize, (usize, u64)>,
}

/// A view heap's page table, shared by every list using title memory with
/// the heap bound, and the views of the copies it names.
struct Shared {
    /// The host heap it was made for (a heap made later at a released one's
    /// address is another).
    host: usize,
    table: ID3D12Resource,
    data: usize,
    gpu: u64,
    /// The null views entries without a copy name.
    null: u32,
    /// Each copy's views (their first slots, one per [`pieces`]), by
    /// copy.
    pairs: HashMap<usize, Vec<u32>>,
    /// Each section's views ([`pieces`] of its buffer), by the
    /// runtime's identity for it: kept, as the sections are.
    sections: HashMap<usize, Vec<u32>>,
    /// The copies' generation it names ([`crate::shadow::generation`]).
    generation: u64,
    layout: Arc<Layout>,
    /// What the last build left ([`Scratch`]).
    scratch: Scratch,
}

// SAFETY: `data` is the persistent mapping of `table`, written only under
// the lock; D3D12 resources are free-threaded.
unsafe impl Send for Shared {}

/// Page tables by view heap (the title heap's address, or [`OURS`]).
static SHARED: Mutex<Vec<(usize, Shared)>> = Mutex::new(Vec::new());

fn shared() -> std::sync::MutexGuard<'static, Vec<(usize, Shared)>> {
    SHARED.lock().unwrap_or_else(|e| e.into_inner())
}

/// Runs `f` on the host heap behind view heap `key` while it cannot go
/// away; None if it is gone or has no host heap.
fn with_heap<R>(key: usize, f: impl FnOnce(&HostHeap) -> R) -> Option<R> {
    if key == OURS {
        return heap().map(f);
    }
    crate::descriptor::with_host(key, f)
}

/// Since the last frame line: draws and dispatches with shaders using title
/// memory (by pipeline), page tables written, pages copied back, pages and
/// 256 MiB regions missed (no copy), and the first missed addresses.
#[derive(Default)]
struct Stats {
    uses: std::collections::BTreeMap<String, u64>,
    tables: u64,
    written: u64,
    /// Pages shaders wrote that were not copied back: their list read
    /// memory with no copy, so what they computed is not the console's.
    withheld: u64,
    /// The same for ranges written through views (bytes).
    withheld_bytes: u64,
    missed_pages: u64,
    /// Of them, pages the title has not committed (they withhold nothing).
    missed_uncommitted: u64,
    /// Pages written through an in-place copy's or a section's null view
    /// (dropped).
    dropped_in_place: u64,
    /// Pages shaders wrote through a section where they are (with writes
    /// there let through).
    written_in_place: u64,
    missed_regions: u64,
    first_missed: Vec<u64>,
    /// Missed pages given a copy, left out (not committed), and missed
    /// regions given a block ([`cover_missed`]).
    covered: u64,
    uncommitted: u64,
    /// Missed committed pages no copy could be made of.
    refused: u64,
    /// Title buffers given a copy before any view of them (with
    /// [`shows_sections`]), and their bytes.
    eager: u64,
    eager_bytes: u64,
    blocked: u64,
}

static STATS: std::sync::Mutex<Option<Stats>> = std::sync::Mutex::new(None);

/// Pages the last table written names at their place in a section.
static SHOWN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn stats<R>(f: impl FnOnce(&mut Stats) -> R) -> R {
    f(STATS.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default())
}

/// `bytes` of a range shaders wrote through a view did not go back into
/// title memory: their list read memory with no copy.
pub(crate) fn note_withheld(bytes: u64) {
    stats(|s| s.withheld_bytes += bytes);
}

/// A draw or dispatch of `pipeline` uses title memory.
pub(crate) fn note_use(pipeline: &str) {
    stats(|s| *s.uses.entry(pipeline.to_owned()).or_default() += 1);
}

/// Logs what title memory did since the last call, if anything: a line per
/// presented frame while shaders use it.
pub(crate) fn log_frame() {
    let s = stats(std::mem::take);
    if s.uses.is_empty() && s.written + s.withheld + s.withheld_bytes + s.missed_pages + s.missed_regions + s.covered == 0 {
        return;
    }
    let mut uses: Vec<(&String, &u64)> = s.uses.iter().collect();
    uses.sort_by(|a, b| b.1.cmp(a.1));
    let uses: Vec<String> = uses.iter().take(32).map(|(p, n)| format!("{n} {p}")).collect();
    let missed: Vec<String> = s.first_missed.iter().map(|a| format!("{a:#x}")).collect();
    tracing::info!(
        "title memory this frame: {} draws/dispatches ({}), {} page tables ({} pages shown from sections), {} pages \
         copied back, {} written in place, {} withheld and {:.1} MB of views kept (their list read memory with no copy), missed {} pages \
         ({} not committed) and {} 256 MiB regions with no copy, {} pages written in place dropped (first missed: {}); {} missed pages given a copy, {} not committed, {} refused, \
         {} regions given a block; {} buffers ({:.1} MB) copied before a view",
        s.uses.values().sum::<u64>(),
        uses.join(", "),
        s.tables,
        SHOWN.load(std::sync::atomic::Ordering::Relaxed),
        s.written,
        s.written_in_place,
        s.withheld,
        s.withheld_bytes as f64 / 1e6,
        s.missed_pages,
        s.missed_uncommitted,
        s.missed_regions,
        s.dropped_in_place,
        missed.join(" "),
        s.covered,
        s.uncommitted,
        s.refused,
        s.blocked,
        s.eager,
        s.eager_bytes as f64 / 1e6
    );
}

/// Our view heap for lists that bind none of the title's (dynamic slots
/// only).
pub(crate) fn heap() -> Option<&'static crate::descriptor::host::HostHeap> {
    static HEAP: std::sync::OnceLock<Option<crate::descriptor::host::HostHeap>> =
        std::sync::OnceLock::new();
    HEAP.get_or_init(|| crate::descriptor::host::HostHeap::new(false, 0))
        .as_ref()
}

/// A copy's bytes the views of each piece of it start after the one before: a
/// raw view holds at most [`RAW_VIEW_LIMIT`] bytes, so a longer copy is
/// viewed in pieces this far apart, each as long as a view may be, and a
/// page belongs to the piece it starts in: an access in it has at least
/// this many bytes of view past the page (none crosses that).
const PIECE_STEP: u64 = RAW_VIEW_LIMIT / 2;

/// The view pieces of a copy of `len` bytes: (first byte, bytes) each;
/// piece `i` starts at `i` × [`PIECE_STEP`].
fn pieces(len: u64) -> Vec<(u64, u64)> {
    (0..piece_count(len)).map(|i| (i * PIECE_STEP, (len - i * PIECE_STEP).min(RAW_VIEW_LIMIT))).collect()
}

/// How many [`pieces`] a copy of `len` bytes has.
fn piece_count(len: u64) -> u64 {
    if len <= RAW_VIEW_LIMIT { 1 } else { 1 + (len - RAW_VIEW_LIMIT).div_ceil(PIECE_STEP) }
}

/// The piece of a copy of `len` bytes at `start` that page `page` (title
/// address / 64 KiB) belongs to ([`pieces`]).
fn piece_of(start: u64, len: u64, page: u64) -> usize {
    let n = piece_count(len) as usize;
    (((page << 16).saturating_sub(start) / PIECE_STEP) as usize).min(n - 1)
}

/// What the page tables' views take now, logged every 5 s (diagnostics):
/// the copies and shown sections there are, the view pairs they take
/// ([`pieces`], the `pairs` of the descriptor usage line), and how much
/// of that is copies longer than one raw view.
#[cfg(feature = "diagnostics")]
fn note_views(copies: &[(u64, u64)], sections: &std::collections::HashMap<usize, Vec<u32>>) {
    static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(5)) {
            return;
        }
        *last = Some(std::time::Instant::now());
    }
    let parts = |(_, len): &(u64, u64)| pieces(len.next_multiple_of(4)).len() as u64;
    let of: Vec<u64> = copies.iter().map(parts).collect();
    let (pairs, long, most) = (
        of.iter().sum::<u64>(),
        of.iter().filter(|&&p| p > 1).count(),
        of.iter().max().copied().unwrap_or(0),
    );
    let shown: u64 = sections.values().map(|own| own.len() as u64).sum();
    tracing::info!(
        "page table views: {} copies in {} view pairs ({long} longer than one view, most {most} pieces, \
         {:.1} pairs a copy), {} sections in {shown} pairs; {} heap slots",
        copies.len(),
        pairs,
        pairs as f64 / copies.len().max(1) as f64,
        sections.len(),
        (pairs + shown) * u64::from(victory_shader::emit::MEMORY_VIEWS)
    );
}

/// What page-table entries name the views at heap indices `slots` as: with
/// shaders' writes there dropped, unless the page takes `writes`.
fn entries(slots: &[u32], writes: bool) -> Vec<u32> {
    let drops = if writes { 0 } else { MEMORY_DROPS_WRITES };
    slots.iter().map(|&slot| slot | drops).collect()
}

/// A title view of a section for [`table`]: title start, bytes, offset in
/// the section, the section's bytes, the entries naming the views of its
/// [`pieces`] ([`entries`]).
struct Seen<'a> {
    start: u64,
    len: u64,
    offset: u64,
    size: u64,
    pairs: &'a [u32],
    /// The section's identity (the runtime's).
    section: usize,
}

/// The page table for host copies of title memory `copies` (start,
/// bytes; `missed[k]`: copy k was made for missed pages alone,
/// [`Shadow::holds_missed_pages`]), the entries naming the views of copy k's [`pieces`]
/// ([`entries`]) in `pairs[k]`, `null` the null pair: the table's dwords, the level-1 index
/// of each block, and what each entry names. Pages of `shown` (section
/// views) no copy holds name their place in the section. At most
/// [`CAPACITY`] blocks besides the null one. `regions`: level-1 indices
/// given a block though nothing may be in them (after the others' blocks),
/// so that a miss there names its page.
#[cfg(test)]
fn table(
    copies: &[(u64, u64)],
    pairs: &[Vec<u32>],
    null: u32,
    shown: &[Seen],
    regions: &[usize],
) -> (Vec<u32>, Vec<usize>, Vec<Option<Holder>>) {
    let missed = vec![false; copies.len()];
    let (dwords, blocks, owner, _) = table_and_places(copies, &missed, pairs, null, shown, regions);
    (dwords, blocks, owner)
}

/// [`table`], and where each entry naming a section page is: entry →
/// (section, offset of the page in it).
#[cfg(test)]
#[allow(clippy::type_complexity)]
fn table_and_places(
    copies: &[(u64, u64)],
    missed: &[bool],
    pairs: &[Vec<u32>],
    null: u32,
    shown: &[Seen],
    regions: &[usize],
) -> (Vec<u32>, Vec<usize>, Vec<Option<Holder>>, HashMap<usize, (usize, u64)>) {
    let mut scratch = Scratch::default();
    let (mut owner, mut places) = (Vec::new(), HashMap::new());
    let blocks = table_into(copies, missed, &[], pairs, null, shown, regions, &mut scratch, &mut owner, Some(&mut places));
    (scratch.dwords, blocks, owner, places)
}

/// What building a page table needs and leaves, kept from one build to the
/// next ([`Shared::rewrite`]): a world builds one a frame, and memory this
/// large taken afresh each time is ~20,000 page faults, most of the build.
#[derive(Default)]
struct Scratch {
    level1: Vec<u32>,
    owner: Vec<Option<(usize, bool)>>,
    seen: Vec<Option<[u32; 2]>>,
    /// The table's dwords, as [`table`] gives them.
    dwords: Vec<u32>,
}

/// What a copy is, for the page table: of copies holding a page whole, the
/// later kind takes it ([`table_into`]).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) enum Kind {
    /// A loose window: memory outside title buffers, copied in 4 MiB
    /// windows where an access reached past the copies in place there.
    Window,
    /// Title memory used in place: the GPU writes it itself, and a buffer
    /// in it is viewed there, so a window made over it later yields (a
    /// BVH builder pass writing through such a view and the next reading
    /// by address otherwise saw two memories; problem
    /// `title-read-minus-one`).
    InPlace,
    /// A title buffer's copy: views of the buffer use it, so it takes its
    /// pages from copies in place (a buffer copied before the section view
    /// around it was opened), and its writes reach title memory by
    /// copy-back.
    Buffer,
}

/// [`table_and_places`] into memory kept from the last build: the dwords
/// into `scratch.dwords`, what each entry names into `owner` (both cleared
/// first), and with `places` the section pages' places; returns the blocks.
/// `kinds`: what each copy is ([`Kind`]; missing: a buffer's copy).
#[allow(clippy::too_many_arguments)]
fn table_into(
    copies: &[(u64, u64)],
    missed: &[bool],
    kinds: &[Kind],
    pairs: &[Vec<u32>],
    null: u32,
    shown: &[Seen],
    regions: &[usize],
    scratch: &mut Scratch,
    owner_out: &mut Vec<Option<Holder>>,
    mut places: Option<&mut HashMap<usize, (usize, u64)>>,
) -> Vec<usize> {
    if let Some(p) = places.as_deref_mut() {
        p.clear();
    }
    // By kind, then larger first: a copy holding a page whole takes it
    // from those before ([`Kind`]).
    let kind = |k: usize| kinds.get(k).copied().unwrap_or(Kind::Buffer);
    let mut order: Vec<usize> = (0..copies.len()).collect();
    order.sort_by_key(|&k| (kind(k), std::cmp::Reverse(copies[k].1)));
    let Scratch { level1, owner, seen, dwords } = scratch;
    level1.clear();
    level1.resize(LEVEL1, 0);
    // Block 0 is the null block (no copy).
    let mut blocks = vec![usize::MAX];
    owner.clear();
    owner.resize(BLOCK, None);
    seen.clear();
    seen.resize(BLOCK, None);
    let mut full = false;
    for &k in &order {
        let (start, len) = copies[k];
        if len == 0 || start + len > 1 << 40 {
            continue;
        }
        for page in start >> 16..=(start + len - 1) >> 16 {
            let l1 = (page >> 12) as usize;
            if level1[l1] == 0 {
                if blocks.len() > CAPACITY {
                    full = true;
                    continue;
                }
                level1[l1] = blocks.len() as u32;
                blocks.push(l1);
                owner.resize(owner.len() + BLOCK, None);
                seen.resize(seen.len() + BLOCK, None);
            }
            let entry = level1[l1] as usize * BLOCK + (page & 0xFFF) as usize;
            // Larger copies come first: a copy holding the whole page takes
            // it from them; one holding part of it only takes it if free.
            // Missed pages' copies take none from another holding it whole.
            let whole = page << 16 >= start && (page + 1) << 16 <= start + len;
            let yields = missed[k] && owner[entry].is_some_and(|(o, whole)| whole && !missed[o]);
            if (whole && !yields) || owner[entry].is_none() {
                owner[entry] = Some((k, whole));
            }
        }
    }
    for v in shown {
        // The runtime maps whole 64 KiB pages; another view names no page.
        if v.len == 0 || v.start % (1 << 16) != 0 || v.offset % (1 << 16) != 0 || v.start + v.len > 1 << 40 {
            continue;
        }
        for page in v.start >> 16..=(v.start + v.len - 1) >> 16 {
            let l1 = (page >> 12) as usize;
            if level1[l1] == 0 {
                if blocks.len() > CAPACITY {
                    full = true;
                    continue;
                }
                level1[l1] = blocks.len() as u32;
                blocks.push(l1);
                owner.resize(owner.len() + BLOCK, None);
                seen.resize(seen.len() + BLOCK, None);
            }
            let entry = level1[l1] as usize * BLOCK + (page & 0xFFF) as usize;
            if owner[entry].is_some() {
                continue;
            }
            // The page's byte in the section, through its piece's view:
            // address low dword - base = offset in that view.
            let at = v.offset + ((page << 16) - v.start);
            let p = piece_of(0, v.size, at >> 16);
            if let Some(&pair) = v.pairs.get(p) {
                seen[entry] = Some([pair, ((page << 16) as u32).wrapping_sub((at - p as u64 * PIECE_STEP) as u32)]);
                if let Some(places) = places.as_deref_mut() {
                    places.insert(entry, (v.section, at));
                }
            }
        }
    }
    for &l1 in regions {
        if l1 < LEVEL1 && level1[l1] == 0 && blocks.len() <= CAPACITY {
            level1[l1] = blocks.len() as u32;
            blocks.push(l1);
            owner.resize(owner.len() + BLOCK, None);
            seen.resize(seen.len() + BLOCK, None);
        }
    }
    if full {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!(CAPACITY, "title memory copies in more 256 MiB regions than a page table has room for: the rest read as missing"));
    }
    dwords.clear();
    dwords.reserve(level1.len() + 2 * owner.len());
    dwords.extend_from_slice(level1);
    for (entry, o) in owner.iter().enumerate() {
        let entry = match *o {
            Some((k, _)) => {
                let (start, len) = copies[k];
                let page = ((blocks[entry / BLOCK] as u64) << 12) | (entry % BLOCK) as u64;
                let p = piece_of(start, len, page);
                [pairs[k][p], (start + p as u64 * PIECE_STEP) as u32]
            }
            None => seen[entry].unwrap_or([null, 0]),
        };
        dwords.extend(entry);
    }
    owner_out.clear();
    owner_out.extend(owner.iter().zip(seen.iter()).map(|(o, v)| match (o, v) {
        (Some((k, _)), _) => Some(Holder::Copy(*k)),
        (None, Some(_)) => Some(Holder::Shown),
        (None, None) => None,
    }));
    blocks
}

impl Shared {
    /// A page table for `heap`, named nothing yet (written at the first
    /// submission that uses it).
    fn new(heap: &HostHeap) -> Option<Shared> {
        let bytes = (LEVEL1 + (CAPACITY + 1) * BLOCK * 2) as u64 * 4;
        let (table, data) = crate::host::host()?.upload_buffer(bytes)?;
        crate::host::name(&table, || "title memory page table".into());
        let null = heap.memory_views()?;
        heap.memory_views_at(null, None, 0, 0);
        // SAFETY: a live buffer.
        let gpu = unsafe { table.GetGPUVirtualAddress() };
        Some(Shared {
            host: std::ptr::from_ref(heap) as usize,
            table,
            data: data as usize,
            gpu,
            null,
            pairs: HashMap::new(),
            sections: HashMap::new(),
            generation: u64::MAX,
            layout: Arc::default(),
            scratch: Scratch::default(),
        })
    }

    /// Names every host copy there is now (`now`: their generation): view
    /// pairs made for new copies, those of copies gone made null and given
    /// back, the table rewritten. Only while no submission runs (the GPU
    /// reads the table and the views).
    fn rewrite(&mut self, heap: &HostHeap, now: u64) {
        #[cfg(feature = "diagnostics")]
        let collecting = crate::watch::Timed::new(crate::copystat::C::MemCopiesUs);
        let copies = crate::shadow::for_tables();
        let live: HashSet<usize> = copies.iter().map(|c| Arc::as_ptr(c) as usize).collect();
        self.pairs.retain(|copy, slots| {
            let keep = live.contains(copy);
            if !keep {
                for &slot in slots.iter() {
                    heap.memory_views_at(slot, None, 0, 0);
                    heap.free_memory_views(slot);
                }
            }
            keep
        });
        let (mut named, mut slots) = (Vec::with_capacity(copies.len()), Vec::with_capacity(copies.len()));
        for c in copies {
            let key = Arc::as_ptr(&c) as usize;
            let slot = match self.pairs.get(&key) {
                Some(own) => own.clone(),
                None => {
                    let parts = pieces(c.range().1.next_multiple_of(4));
                    let mut own = Vec::with_capacity(parts.len());
                    for &(first, bytes) in &parts {
                        let Some(slot) = heap.memory_views() else { break };
                        heap.memory_views_at(slot, Some(&c.buffer), first, bytes);
                        own.push(slot);
                    }
                    if own.len() < parts.len() {
                        for &slot in &own {
                            heap.memory_views_at(slot, None, 0, 0);
                            heap.free_memory_views(slot);
                        }
                        static ONCE: std::sync::Once = std::sync::Once::new();
                        ONCE.call_once(|| tracing::warn!("no descriptor slots for a title memory copy's views: it reads as missing"));
                        continue;
                    }
                    self.pairs.insert(key, own.clone());
                    own
                }
            };
            // In place, the GPU writes title memory itself, where a list's
            // writes cannot be withheld: unless [`writes_in_place`], they
            // are dropped, and the list's withheld ([`Missed`]).
            slots.push(entries(&slot, writes_in_place() || !c.is_in_place()));
            named.push(c);
        }
        let ranges: Vec<(u64, u64)> = named.iter().map(|c| c.range()).collect();
        let missed: Vec<bool> = named.iter().map(|c| c.holds_missed_pages()).collect();
        let windows = crate::shadow::loose_windows();
        let kinds: Vec<Kind> = named
            .iter()
            .map(|c| {
                if c.is_in_place() {
                    Kind::InPlace
                } else if windows.contains(&(Arc::as_ptr(c) as usize)) {
                    Kind::Window
                } else {
                    Kind::Buffer
                }
            })
            .collect();
        #[cfg(feature = "diagnostics")]
        drop(collecting);
        #[cfg(feature = "diagnostics")]
        let showing = crate::watch::Timed::new(crate::copystat::C::MemShownUs);
        let shown = if shows_sections() { crate::inplace::shown() } else { Arc::default() };
        for (id, buffer, size) in &shown.sections {
            if self.sections.contains_key(id) {
                continue;
            }
            let parts = pieces(*size);
            let mut own = Vec::with_capacity(parts.len());
            for &(first, bytes) in &parts {
                let Some(slot) = heap.memory_views() else { break };
                heap.memory_views_at(slot, Some(buffer), first, bytes);
                own.push(slot);
            }
            if own.len() == parts.len() {
                self.sections.insert(*id, own);
            } else {
                for &slot in &own {
                    heap.memory_views_at(slot, None, 0, 0);
                    heap.free_memory_views(slot);
                }
            }
        }
        // As in-place copies: the GPU writes title memory itself.
        let sections: HashMap<usize, Vec<u32>> =
            self.sections.iter().map(|(&id, own)| (id, entries(own, writes_in_place()))).collect();
        #[cfg(feature = "diagnostics")]
        note_views(&ranges, &sections);
        let seen: Vec<Seen> = shown
            .views
            .iter()
            .filter_map(|&(start, len, k, offset)| {
                let (id, _, size) = &shown.sections[k];
                Some(Seen { start, len, offset, size: *size, pairs: sections.get(id)?, section: *id })
            })
            .collect();
        #[cfg(feature = "diagnostics")]
        drop(showing);
        let regions: Vec<usize> = MISSES.lock().unwrap_or_else(|e| e.into_inner()).regions.iter().copied().collect();
        // The last layout's memory, where no list holds it any more.
        let (mut owner, mut places) = match Arc::get_mut(&mut self.layout) {
            Some(last) => (std::mem::take(&mut last.owner), std::mem::take(&mut last.places)),
            None => Default::default(),
        };
        // Where each section page is: read by the misses probe alone.
        #[cfg(feature = "diagnostics")]
        let keep_places = miss_probe::on();
        #[cfg(not(feature = "diagnostics"))]
        let keep_places = false;
        places.clear();
        #[cfg(feature = "diagnostics")]
        let placing = crate::watch::Timed::new(crate::copystat::C::MemPlaceUs);
        let blocks = table_into(
            &ranges,
            &missed,
            &kinds,
            &slots,
            self.null,
            &seen,
            &regions,
            &mut self.scratch,
            &mut owner,
            keep_places.then_some(&mut places),
        );
        #[cfg(feature = "diagnostics")]
        drop(placing);
        SHOWN.store(owner.iter().filter(|o| **o == Some(Holder::Shown)).count() as u64, std::sync::atomic::Ordering::Relaxed);
        let dwords = &self.scratch.dwords;
        #[cfg(feature = "diagnostics")]
        let writing = crate::watch::Timed::new(crate::copystat::C::MemTableUs);
        // SAFETY: the mapping has room for `CAPACITY` blocks, which `table`
        // keeps to; no submission runs.
        unsafe { std::ptr::copy_nonoverlapping(dwords.as_ptr(), self.data as *mut u32, dwords.len()) };
        #[cfg(feature = "diagnostics")]
        {
            drop(writing);
            crate::copystat::add(crate::copystat::C::MemTableDwords, dwords.len() as u64);
        }
        tracing::debug!(copies = ranges.len(), blocks = blocks.len() - 1, "title memory page table");
        self.layout = Arc::new(Layout {
            copies: named,
            blocks,
            owner,
            places,
        });
        self.generation = now;
        stats(|s| s.tables += 1);
    }
}

/// The page table of view heap `key`, as the last submission using it
/// left it.
fn layout(key: usize) -> Arc<Layout> {
    shared()
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, s)| s.layout.clone())
        .unwrap_or_default()
}

/// Pages and regions page tables missed, for [`cover_missed`].
struct Misses {
    /// Missed pages (title address / 64 KiB) not handled yet.
    pages: BTreeSet<u64>,
    /// Missed 256 MiB regions (level-1 index) not handled yet.
    new_regions: BTreeSet<usize>,
    /// Regions every table gives a block.
    regions: BTreeSet<usize>,
    /// Pages handled: given a copy, or not committed then.
    seen: BTreeSet<u64>,
}

static MISSES: Mutex<Misses> =
    Mutex::new(Misses { pages: BTreeSet::new(), new_regions: BTreeSet::new(), regions: BTreeSet::new(), seen: BTreeSet::new() });

/// Whether page tables let shaders write in-place copies, as the console
/// GPU writes title memory (`VICTORY_INPLACE_WRITES=0`: no; their UAV is
/// then null, such writes are dropped and withhold the list's other
/// writes). Dropped, they left every list that wrote a section page
/// withheld each frame, its results only in host copies, where a refresh
/// after a title write to the page put title memory's stale bytes over
/// them (a copy program read its size from such bytes: problem
/// `memory-misses`). Unlike a host copy's, these writes land at once, so a
/// list that computed from missed memory is not withheld ([`withheld_by`]).
fn writes_in_place() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_INPLACE_WRITES").map_or(true, |v| v != "0"))
}

/// Whether what a list wrote (through its page table and in the ranges it
/// declared) stays out of title memory: `real` is whether it missed memory
/// the console reads ([`Missed::real`]).
fn withheld(real: bool) -> bool {
    #[cfg(feature = "diagnostics")]
    let forced = miss_probe::forced();
    #[cfg(not(feature = "diagnostics"))]
    let forced = None;
    withheld_by(real, writes_in_place(), forced)
}

/// [`withheld`]'s rule, where page tables let shaders write in-place copies
/// (`in_place`) and a probe may answer for it (`forced`). With such writes
/// let through, they are in title memory already, and keeping back the rest
/// leaves there a part of what the list wrote. Runs compared with and
/// without keeping back point to that as what crashed the title (which
/// part did was not traced).
// shortcut: writes into in-place copies that lists declare land at once too,
// whatever page tables let through; such a list is still withheld.
fn withheld_by(real: bool, in_place: bool, forced: Option<bool>) -> bool {
    forced.unwrap_or(real && !in_place)
}

/// Whether page tables name section pages no copy holds
/// ([`crate::inplace::shown`]): with writes there let through
/// ([`writes_in_place`]), and in tests. With them dropped, a read of such a
/// page is the title's bytes but not what GPU work should have written
/// there, so lists compute from stale data and are withheld all the same
/// (a copy program then looped over stale counts for seconds a frame).
pub(crate) fn shows_sections() -> bool {
    cfg!(test) || writes_in_place()
}

/// Whether to cover missed pages (`VICTORY_COVER_MISSES=0`: no).
fn covering() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_COVER_MISSES").map_or(true, |v| v != "0"))
}

/// After a list ran: the pages (by title address) and 256 MiB regions (by
/// level-1 index) its shaders reached with no copy.
fn note_missed(pages: Vec<u64>, regions: Vec<usize>) {
    let mut m = MISSES.lock().unwrap_or_else(|e| e.into_inner());
    for page in pages {
        let page = page >> 16;
        if !m.seen.contains(&page) {
            m.pages.insert(page);
        }
    }
    for l1 in regions {
        if !m.regions.contains(&l1) {
            m.new_regions.insert(l1);
        }
    }
}

/// A list's page-table misses after a run: pages (title addresses) the
/// title has committed and has no copy of, pages it has not committed, and
/// 256 MiB regions with no block (level-1 indices).
struct Missed {
    committed: Vec<u64>,
    uncommitted: Vec<u64>,
    regions: Vec<usize>,
    /// Pages written through an in-place copy's null UAV: dropped.
    dropped: Vec<u64>,
}

impl Missed {
    /// The misses `marks` (a list's bitmap, left as it is) show against
    /// table `l`.
    fn of(marks: &[u32], l: &Layout) -> Missed {
        let (mut pages, mut regions, mut dropped) = (Vec::new(), Vec::new(), Vec::new());
        for (w, &mark) in marks.iter().enumerate() {
            let mut bits = mark;
            while bits != 0 {
                let entry = w * 32 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let (block, page) = (entry / BLOCK, entry % BLOCK);
                match l.blocks.get(block).filter(|_| block != 0) {
                    None => regions.push(entry),
                    Some(&l1) => match l.owner.get(entry).copied().flatten() {
                        None => pages.push((l1 << 28 | page << 16) as u64),
                        // A mark where a copy or a section is: a write.
                        Some(Holder::Copy(k)) if !writes_in_place() && l.copies.get(k).is_some_and(|c| c.is_in_place()) => {
                            dropped.push((l1 << 28 | page << 16) as u64)
                        }
                        Some(Holder::Shown) if !writes_in_place() => dropped.push((l1 << 28 | page << 16) as u64),
                        Some(_) => {}
                    },
                }
            }
        }
        let (committed, uncommitted) = split_committed(pages);
        Missed { committed, uncommitted, regions, dropped }
    }

    /// Whether the list read memory the console would have read real data
    /// from: a committed page with no copy, or a region that names no page.
    fn real(&self) -> bool {
        !self.committed.is_empty() || !self.regions.is_empty() || !self.dropped.is_empty()
    }
}

/// `pages` (title addresses) split into those the title has committed and
/// the others, asking the address space once per region.
fn split_committed(mut pages: Vec<u64>) -> (Vec<u64>, Vec<u64>) {
    pages.sort_unstable();
    pages.dedup();
    let (mut yes, mut no) = (Vec::new(), Vec::new());
    let mut region: Option<(u64, u64, bool)> = None;
    for at in pages {
        let (_, _, committed) = match region {
            Some(r) if r.0 <= at && at < r.1 => r,
            _ => *region.insert(query(at)),
        };
        if committed { yes.push(at) } else { no.push(at) }
    }
    (yes, no)
}

/// The address-space region holding `at`: (start, end, whether it is
/// title memory the title has committed). Committed memory that is not
/// the title's (`crate::watch::is_title_memory`) is not.
fn query(at: u64) -> (u64, u64, bool) {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, VirtualQuery};
    let mut info = MEMORY_BASIC_INFORMATION::default();
    #[cfg(feature = "diagnostics")]
    let asked = std::time::Instant::now();
    // SAFETY: a query of our own address space into a local.
    let got = unsafe { VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
    #[cfg(feature = "diagnostics")]
    crate::copystat::part(crate::copystat::PART_QUERY_MISSED, asked.elapsed().as_nanos() as u64);
    if got == 0 || info.RegionSize == 0 {
        return (at, at + 1, false);
    }
    let start = info.BaseAddress as u64;
    let title = info.State == MEM_COMMIT && crate::watch::is_title_memory(at as usize);
    (start, start + info.RegionSize as u64, title)
}

/// Whether the title has committed its page at `at`.
fn committed(at: u64) -> bool {
    query(at).2
}

/// Before a submission's tables: a copy for each page shaders missed that
/// the title has committed (`crate::shadow::find`: its buffer's, or loose
/// memory's), a block in every table for each region they missed. Copies
/// made change the generation, so tables are rewritten.
fn cover_missed() {
    let (pages, regions) = {
        let mut m = MISSES.lock().unwrap_or_else(|e| e.into_inner());
        let pages = std::mem::take(&mut m.pages);
        let regions = std::mem::take(&mut m.new_regions);
        m.regions.extend(&regions);
        (pages, regions)
    };
    if pages.is_empty() && regions.is_empty() {
        return;
    }
    let (mut covered, mut uncommitted, mut refused) = (0, 0, 0);
    // Pages not asked about again: not committed, or no copy made.
    let mut done = Vec::new();
    // Runs of committed pages, at most 4 MiB each, one copy per run.
    let mut runs: Vec<(u64, u64)> = Vec::new();
    for page in pages {
        if !committed(page << 16) {
            uncommitted += 1;
            done.push(page);
            continue;
        }
        match runs.last_mut() {
            Some((first, n)) if *first + *n == page && *n < 64 => *n += 1,
            _ => runs.push((page, 1)),
        }
    }
    for (first, n) in runs {
        if crate::shadow::cover(first << 16, n << 16).is_some() {
            covered += n;
        } else {
            refused += n;
            done.extend(first..first + n);
        }
    }
    MISSES.lock().unwrap_or_else(|e| e.into_inner()).seen.extend(done);
    if !regions.is_empty() {
        crate::shadow::changed(crate::shadow::Why::Covered);
    }
    stats(|s| {
        s.covered += covered;
        s.uncommitted += uncommitted;
        s.refused += refused;
        s.blocked += regions.len() as u64;
    });
}

/// At submission, for a list using title memory with view heap `key`
/// bound: the heap's page table names every host copy there is, each
/// brought up to date (`add` takes a copy's range, once per submission
/// until a step writes title memory).
pub(crate) fn prepare(key: usize, mut add: impl FnMut(&Arc<Shadow>, usize, usize)) {
    #[cfg(feature = "diagnostics")]
    use crate::copystat::C;
    #[cfg(feature = "diagnostics")]
    let eager = crate::watch::Timed::new(C::MemEagerUs);
    if shows_sections() {
        let (buffers, bytes) = crate::shadow::copy_every_buffer();
        stats(|s| {
            s.eager += buffers;
            s.eager_bytes += bytes;
        });
    }
    #[cfg(feature = "diagnostics")]
    drop(eager);
    #[cfg(feature = "diagnostics")]
    let covering = crate::watch::Timed::new(C::MemCoverUs);
    cover_missed();
    #[cfg(feature = "diagnostics")]
    drop(covering);
    // A table a submission left running reads is rewritten once it is
    // complete (`crate::overlap`); waited for outside the locks.
    let wait = crate::overlap::reads_table(key);
    let look = |wait: bool| {
        with_heap(key, |heap| {
            let mut shared = shared();
            let host = std::ptr::from_ref(heap) as usize;
            let (_, s) = shared.iter_mut().find(|(k, s)| *k == key && s.host == host)?;
            let now = crate::shadow::generation();
            if s.generation != now {
                if wait {
                    return Some(None);
                }
                #[cfg(feature = "diagnostics")]
                let _rewriting = crate::watch::Timed::new(C::MemRewriteUs);
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(C::MemRewrites, 1);
                s.rewrite(heap, now);
            }
            Some(Some(s.layout.clone()))
        })
        .flatten()
    };
    let layout = match look(wait) {
        Some(None) => {
            crate::overlap::land(crate::overlap::Reason::Table);
            look(false).flatten()
        }
        found => found.flatten(),
    };
    #[cfg(feature = "diagnostics")]
    if let Some(l) = &layout {
        miss_probe::snapshot(l);
    }
    #[cfg(feature = "diagnostics")]
    let _adding = crate::watch::Timed::new(C::MemAddUs);
    for c in layout.iter().flat_map(|l| &l.copies) {
        let (start, len) = c.range();
        add(c, start as usize, len as usize);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(C::MemAdded, 1);
    }
}

/// `list` uses title memory with view heap `key` bound: the heap's page
/// table (made on first use) and a page bitmap of the list's, the table
/// brought up to date at each submission of the list, its written pages
/// copied back after.
pub(crate) fn bind(list: &HostList, key: usize) -> Option<Map> {
    let table = with_heap(key, |heap| {
        let mut shared = shared();
        let host = std::ptr::from_ref(heap) as usize;
        if let Some((_, s)) = shared.iter().find(|(k, s)| *k == key && s.host == host) {
            list.keep(&s.table);
            return Some(s.gpu);
        }
        // A released heap's table goes with it (lists that name it hold it).
        shared.retain(|(k, _)| *k != key);
        let s = Shared::new(heap)?;
        list.keep(&s.table);
        let gpu = s.gpu;
        shared.push((key, s));
        Some(gpu)
    })
    .flatten()?;
    let bits = (CAPACITY + 1) * BLOCK;
    // In video memory, its marks read back after each submission of the
    // list (before the work below), which the list keeps.
    let bitmap = crate::host::host()?.mark_bits(mark_bytes())?;
    crate::host::name(&bitmap.gpu, || MARKS_NAME.into());
    let words = bits / 32;
    // SAFETY: a live buffer.
    let dirty = unsafe { bitmap.gpu.GetGPUVirtualAddress() };
    list.read_marks(&bitmap);
    list.defer_memory(key);
    let precise: Arc<Mutex<Vec<(u64, u64)>>> = Arc::default();
    let byte_for_byte = precise.clone();
    #[cfg(feature = "diagnostics")]
    let split: Arc<Mutex<Vec<(String, crate::host::MarkBits)>>> = Arc::default();
    #[cfg(feature = "diagnostics")]
    let by_program = split.clone();
    let data = bitmap.data;
    // The list's misses, classified once after each run (its `defer_missed`
    // check runs before its copy-backs), for the copy-backs.
    let classified: Arc<Mutex<Option<Missed>>> = Arc::default();
    let first_look = classified.clone();
    #[cfg(feature = "diagnostics")]
    let merged_first = by_program.clone();
    list.defer_missed(move || {
        let l = layout(key);
        // SAFETY: the bitmap is mapped and the list's run is over.
        let marks = unsafe { std::slice::from_raw_parts_mut(data as *mut u32, words) };
        #[cfg(feature = "diagnostics")]
        miss_probe::merge(&merged_first, marks, &l);
        let missed = Missed::of(marks, &l);
        let real = missed.real();
        *first_look.lock().unwrap_or_else(|e| e.into_inner()) = Some(missed);
        withheld(real)
    });
    list.defer_after(move || {
        let l = layout(key);
        let Layout { copies, blocks, owner, .. } = &*l;
        let precise = byte_for_byte.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: the bitmap is mapped and the list's run is over.
        let marks = unsafe { std::slice::from_raw_parts_mut(data as *mut u32, words) };
        #[cfg(feature = "diagnostics")]
        miss_probe::merge(&by_program, marks, &l);
        let missed = classified.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_else(|| Missed::of(marks, &l));
        let (mut writes, mut in_place) = (Vec::new(), 0);
        for (w, mark) in marks.iter_mut().enumerate() {
            let mut bits = std::mem::take(mark);
            while bits != 0 {
                let entry = w * 32 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let (block, page) = (entry / BLOCK, entry % BLOCK);
                let Some(&l1) = blocks.get(block).filter(|_| block != 0) else {
                    continue;
                };
                let at = (l1 << 28 | page << 16) as u64;
                match owner.get(entry) {
                    Some(Some(Holder::Copy(k))) if !precise.iter().any(|&(a, n)| a < at + (1 << 16) && at < a + n) => {
                        writes.push((*k, at));
                    }
                    // Written where it is, where writes there are let through.
                    Some(Some(Holder::Shown)) if writes_in_place() => in_place += 1,
                    _ => {}
                }
            }
        }
        // What shaders computed from memory with no copy (read as zeros) is
        // not the console's: it does not go into title memory, where it broke
        // the title's own data (garbage pointers in title threads, run c1).
        // Pages the title has not committed (unmapped parts of its
        // reservations, or no allocation) do not count: the console GPU
        // reads and writes unmapped pages without faulting (partially
        // resident resources rely on it), and the null view reads zeros and
        // drops writes. A 256 MiB region with no block names no page, so it
        // counts.
        // shortcut: root UAV writes of such a list still go back (their
        // bytes, `Shadow::gpu_writes`).
        if covering() {
            note_missed(missed.committed.clone(), missed.regions.clone());
        }
        let withheld = if withheld(missed.real()) { writes.len() as u64 } else { 0 };
        let mut written = 0;
        if withheld == 0 {
            crate::shadow::bring_back_pages(writes.iter().map(|&(k, at)| (&*copies[k], at as usize)));
        }
        for &(k, at) in writes.iter().take_while(|_| withheld == 0) {
            let n = copies[k].copy_back_page(at as usize);
            tracing::debug!(
                page = format_args!("{at:#x}"),
                copy = format_args!("{:#x?}", copies[k].range()),
                bytes = n,
                "title memory page written back"
            );
            written += 1;
        }
        stats(|s| {
            s.written += written;
            s.written_in_place += in_place;
            s.withheld += withheld;
            s.missed_pages += (missed.committed.len() + missed.uncommitted.len()) as u64;
            s.missed_uncommitted += missed.uncommitted.len() as u64;
            s.dropped_in_place += missed.dropped.len() as u64;
            s.missed_regions += missed.regions.len() as u64;
            let first = missed
                .committed
                .iter()
                .copied()
                .chain(missed.regions.iter().map(|&l1| (l1 as u64) << 28))
                .chain(missed.uncommitted.iter().copied());
            let room = 4usize.saturating_sub(s.first_missed.len());
            s.first_missed.extend(first.take(room));
        });
    });
    Some(Map {
        table,
        dirty,
        precise,
        #[cfg(feature = "diagnostics")]
        split,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Held by every test whose lists a submission runs, and by tests that
    /// let an in-place copy go and unmap its view at once: a submission
    /// rewrites page tables that name every copy there is (a table keeps
    /// the copies it names, and their views, until the next submission
    /// rewrites it), makes raised textures resident, clears the views'
    /// written-pages bitmap and retries held pool releases, so a test
    /// expecting any of that state to be its own needs the others' lists
    /// to run before or after it, never beside it.
    pub(crate) fn tables() -> std::sync::MutexGuard<'static, ()> {
        static TABLES: std::sync::Mutex<()> = std::sync::Mutex::new(());
        TABLES.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The shader's lookup (`victory_shader` lowering) over a table's
    /// dwords: the view index and the byte offset in that view.
    fn look_up(dwords: &[u32], address: u64) -> (u32, u32) {
        let (lo, hi) = (address as u32, (address >> 32) as u32);
        let inside = hi < 256;
        let l1 = if inside { hi << 4 | lo >> 28 } else { 0 };
        let block = if inside { dwords[l1 as usize] } else { 0 };
        let entry = block << 12 | (lo >> 16 & 0xFFF);
        let at = 4096 + 2 * entry as usize;
        (dwords[at], lo.wrapping_sub(dwords[at + 1]))
    }

    /// A miss withholds a list's writes only where the console would have
    /// read real data: a committed page with no copy, or a region with no
    /// block (it names no page); not a page the title has not committed.
    #[test]
    fn only_misses_of_committed_memory_withhold() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualFree};
        // Below 2^40, where page tables reach: the first free 256 MiB step.
        let below = |kind, protect| {
            (1u64..LEVEL1 as u64)
                .map(|r| r << 28)
                // SAFETY: a fresh allocation at a free address, freed below.
                .map(|at| unsafe { VirtualAlloc(at as *const _, 1 << 16, kind, protect) } as u64)
                .find(|&p| p != 0)
                .unwrap_or(0)
        };
        let reserved = below(MEM_RESERVE, PAGE_NOACCESS);
        // Write-watched, as the runtime's pools: title memory.
        let committed = below(MEM_RESERVE | MEM_COMMIT | crate::watch::tests::MEM_WRITE_WATCH, PAGE_READWRITE);
        // Committed, but not as title memory is: ours.
        let ours = below(MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
        assert!(reserved != 0 && committed != 0 && ours != 0);
        let (_, blocks, owner) =
            table(&[], &[], 4, &[], &[(reserved >> 28) as usize, (committed >> 28) as usize, (ours >> 28) as usize]);
        let l = Layout { copies: Vec::new(), blocks, owner, places: HashMap::new() };
        let entry = |at: u64| {
            let block = l.blocks.iter().position(|&b| b == (at >> 28) as usize).expect("a block");
            block * BLOCK + (at >> 16 & 0xFFF) as usize
        };
        let words = (l.blocks.len() * BLOCK).div_ceil(32);
        let set = |marks: &mut Vec<u32>, e: usize| marks[e / 32] |= 1 << (e % 32);
        let mut marks = vec![0u32; words];
        set(&mut marks, entry(reserved));
        set(&mut marks, entry(ours));
        let m = Missed::of(&marks, &l);
        let mut expected = vec![reserved, ours];
        expected.sort_unstable();
        assert_eq!(m.uncommitted, expected);
        assert!(!m.real(), "an unmapped page, or memory of ours, reads as on the console");
        set(&mut marks, entry(committed));
        let m = Missed::of(&marks, &l);
        assert_eq!(m.committed, vec![committed]);
        assert!(m.real(), "a committed page with no copy");
        let mut region = vec![0u32; words];
        let none = (0..LEVEL1).find(|r| !l.blocks.contains(r)).unwrap();
        set(&mut region, none);
        assert!(Missed::of(&region, &l).real(), "a region with no block");
        // SAFETY: ours, unused since.
        unsafe {
            VirtualFree(reserved as *mut _, 0, MEM_RELEASE);
            VirtualFree(committed as *mut _, 0, MEM_RELEASE);
            VirtualFree(ours as *mut _, 0, MEM_RELEASE);
        }
    }

    /// A list that missed memory keeps its writes back only where page
    /// tables let none into title memory at once; the probes answer first.
    #[test]
    fn lists_keep_writes_back_only_whole() {
        use super::withheld_by;
        assert!(withheld_by(true, false, None), "it missed memory");
        assert!(!withheld_by(false, false, None), "it missed none");
        assert!(!withheld_by(true, true, None), "some of its writes have landed");
        for (real, in_place) in [(true, true), (true, false), (false, true), (false, false)] {
            assert!(withheld_by(real, in_place, Some(true)));
            assert!(!withheld_by(real, in_place, Some(false)));
        }
    }

    /// A page shaders wrote through an in-place copy lands where it is and
    /// withholds nothing; with such writes off ([`writes_in_place`]) it is
    /// dropped (its entry says so) and withholds the list's writes. A read
    /// of it is no miss.
    #[test]
    fn writes_in_place_land_unless_dropped() {
        let _tables = tables();
        use crate::caps::ExistingHeaps;
        use crate::inplace::FORM;
        use crate::inplace::tests::{unmap_once_retired, view};
        if crate::host::host().is_none() {
            eprintln!("skipped: no host GPU");
            return;
        }
        let len = 2 << 20;
        let at = view(len);
        FORM.set(Some(ExistingHeaps::Part));
        let copy = crate::shadow::cover(at as u64, 1 << 16).expect("a copy");
        FORM.set(None);
        assert!(copy.is_in_place());
        // A table naming the copy at one page of block 1, whatever the
        // view's address: the marks are what is tested.
        let mut owner = vec![None; 2 * BLOCK];
        owner[BLOCK + 5] = Some(Holder::Copy(0));
        let l = Layout { copies: vec![copy.clone()], blocks: vec![usize::MAX, 0x12], owner, places: HashMap::new() };
        let mut marks = vec![0u32; 2 * BLOCK / 32];
        assert!(!Missed::of(&marks, &l).real(), "read: no mark, no miss");
        let entry = BLOCK + 5;
        marks[entry / 32] |= 1 << (entry % 32);
        let m = Missed::of(&marks, &l);
        if writes_in_place() {
            assert!(m.dropped.is_empty() && !m.real(), "a write in place withholds nothing");
        } else {
            assert_eq!(m.dropped, vec![0x12 << 28 | 5 << 16]);
            assert!(m.real(), "a dropped write withholds the list");
        }
        crate::shadow::let_go(at as u64, len as u64);
        drop((l, copy));
        // Another test's table may name the copy until its submission
        // settles.
        assert!(unmap_once_retired(at), "the view unmaps once its copy let go");
    }

    /// A page shaders missed that the title committed has a copy before the
    /// next table, and is asked about again once that copy is gone;
    /// committed memory of ours gets none and is not asked about again.
    #[test]
    fn a_missed_committed_page_gets_a_copy() {
        if crate::host::host().is_none() {
            println!("skipped: no host GPU");
            return;
        }
        let held = |at: u64| {
            crate::shadow::all().iter().any(|c| {
                let (start, len) = c.range();
                start <= at && at < start + len
            })
        };
        // A write-watched pool, as the runtime's, owning the whole 4 MiB
        // window there (no other test's loose copy holds it). Leaked, as
        // its copy outlives the test.
        let at = (crate::watch::tests::pool(128) as u64).next_multiple_of(4 << 20);
        assert!(!held(at), "fresh memory");
        note_missed(vec![at], Vec::new());
        cover_missed();
        assert!(held(at));
        assert!(!MISSES.lock().unwrap().seen.contains(&(at >> 16)), "asked about again if its copy goes");
        // A window of our own (plain committed memory).
        let ours = crate::watch::tests::owned_window(1) as u64;
        note_missed(vec![ours], Vec::new());
        cover_missed();
        assert!(!held(ours), "not the title's");
        assert!(MISSES.lock().unwrap().seen.contains(&(ours >> 16)));
    }

    /// A region shaders missed gets a block with no copy in it: a miss
    /// there names its page (the null pair, entry in that block), not the
    /// region; a region a copy is in keeps the copy's block.
    #[test]
    fn missed_regions_get_blocks_of_their_own() {
        let copies = [(0x40_0000, 0x1_0000)];
        let (dwords, blocks, owner) = table(&copies, &[vec![102]], 100, &[], &[0x9d, 0]);
        assert_eq!(blocks, vec![usize::MAX, 0, 0x9d], "the copy's region first, the missed one after");
        assert_eq!(dwords[0x9d], 2, "the missed region's block");
        assert_eq!(look_up(&dwords, 0x9_d001_2345).0, 100, "the null pair");
        assert_eq!(owner.len(), 3 * BLOCK);
        assert!(owner[2 * BLOCK..].iter().all(Option::is_none));
        assert_eq!(look_up(&dwords, 0x40_0010), (102, 0x10));
    }

    #[test]
    fn addresses_find_the_copy_holding_them() {
        // A 4 MiB window, a buffer inside it from 0x40_0000+0x1_8000
        // (pages in part), and a buffer above 4 GiB.
        let copies = [
            (0x40_0000, 0x40_0000),
            (0x41_8000, 0x3_0000),
            (0xd_1234_0000, 0x2_0000),
        ];
        let (dwords, blocks, owner) = table(&copies, &[vec![102], vec![104], vec![106]], 100, &[], &[]);
        // Window, whole pages of the inner buffer, the high buffer.
        assert_eq!(look_up(&dwords, 0x40_0010), (102, 0x10));
        assert_eq!(look_up(&dwords, 0x42_0004), (104, 0x8004));
        assert_eq!(look_up(&dwords, 0xd_1235_fffc), (106, 0x1_fffc));
        // Pages the inner buffer holds in part stay the window's.
        assert_eq!(look_up(&dwords, 0x41_8000), (102, 0x1_8000));
        assert_eq!(look_up(&dwords, 0x44_0000), (102, 0x4_0000));
        // No copy, and above 2^40: the null pair, which reads nothing.
        assert_eq!(look_up(&dwords, 0x9000_0000).0, 100);
        assert_eq!(look_up(&dwords, 0x200_0000_0000).0, 100);
        // Entries map back to their copy and page.
        let entry = |a: u64| blocks.iter().position(|&l| l == (a >> 28) as usize).unwrap() * BLOCK
            + (a >> 16 & 0xFFF) as usize;
        assert_eq!(owner[entry(0x42_0000)], Some(Holder::Copy(1)));
        assert_eq!(owner[entry(0xd_1234_0000)], Some(Holder::Copy(2)));
        assert_eq!(blocks.len(), 3, "null, low 256 MiB, the high buffer's");
    }

    /// A loose window made over memory used in place yields it: shaders
    /// reaching those pages by address see what the in-place buffer's
    /// views wrote; the window keeps the pages only it holds.
    #[test]
    fn windows_leave_pages_used_in_place_to_them() {
        let copies = [(0x170_0000, 0x20_0000), (0x140_0000, 0x40_0000)];
        let pairs = [vec![102], vec![104]];
        let missed = [false, false];
        let (mut scratch, mut owner) = (Scratch::default(), Vec::new());
        let blocks =
            table_into(&copies, &missed, &[Kind::InPlace, Kind::Window], &pairs, 100, &[], &[], &mut scratch, &mut owner, None);
        let entry = |a: u64| blocks.iter().position(|&l| l == (a >> 28) as usize).unwrap() * BLOCK
            + (a >> 16 & 0xFFF) as usize;
        assert_eq!(owner[entry(0x175_0000)], Some(Holder::Copy(0)), "the in-place copy's");
        assert_eq!(owner[entry(0x150_0000)], Some(Holder::Copy(1)), "the window's own");
    }

    /// A page that a host copy and a smaller copy used in place both hold
    /// whole is the host copy's (views of its buffer use it); what only the
    /// in-place one holds stays its own.
    #[test]
    fn host_copies_take_whole_pages_from_in_place_ones() {
        // A section view used in place from 0x170_0000, and a title buffer
        // copied before it was opened, larger, from 0x140_0000 to 0x180_0000.
        let copies = [(0x170_0000, 0x20_0000), (0x140_0000, 0x40_0000)];
        let pairs = [vec![102], vec![104]];
        let missed = [false, false];
        let (mut scratch, mut owner) = (Scratch::default(), Vec::new());
        let blocks = table_into(&copies, &missed, &[Kind::InPlace, Kind::Buffer], &pairs, 100, &[], &[], &mut scratch, &mut owner, None);
        let entry = |a: u64| blocks.iter().position(|&l| l == (a >> 28) as usize).unwrap() * BLOCK
            + (a >> 16 & 0xFFF) as usize;
        assert_eq!(owner[entry(0x175_0000)], Some(Holder::Copy(1)));
        assert_eq!(look_up(&scratch.dwords, 0x175_0100), (104, 0x35_0100));
        // Past the buffer, the view's.
        assert_eq!(owner[entry(0x185_0000)], Some(Holder::Copy(0)));
        // Without the in-place mark, the smaller copy took it.
        let blocks = table_into(&copies, &missed, &[], &pairs, 100, &[], &[], &mut scratch, &mut owner, None);
        let entry = |a: u64| blocks.iter().position(|&l| l == (a >> 28) as usize).unwrap() * BLOCK
            + (a >> 16 & 0xFFF) as usize;
        assert_eq!(owner[entry(0x175_0000)], Some(Holder::Copy(0)));
    }

    /// A page that a missed pages' copy and another both hold whole is the
    /// other's, whichever is larger or comes first; what only the first
    /// holds whole stays its own, and between two of them the smaller's.
    #[test]
    fn missed_pages_copies_yield_whole_pages() {
        let named = |copies: &[((u64, u64), bool, u32)], at: u64| {
            let of = |copies: &[((u64, u64), bool, u32)]| {
                let ranges: Vec<(u64, u64)> = copies.iter().map(|c| c.0).collect();
                let missed: Vec<bool> = copies.iter().map(|c| c.1).collect();
                let pairs: Vec<Vec<u32>> = copies.iter().map(|c| vec![c.2]).collect();
                look_up(&table_and_places(&ranges, &missed, &pairs, 100, &[], &[]).0, at)
            };
            let reversed: Vec<_> = copies.iter().rev().copied().collect();
            assert_eq!(of(copies), of(&reversed), "whichever comes first");
            of(copies)
        };
        let window = ((0x40_0000, 0x40_0000), false, 102);
        // From a page before the window into it.
        let before = ((0x3f_0000, 0x4_0000), true, 104);
        assert_eq!(named(&[window, before], 0x40_0010), (102, 0x10));
        assert_eq!(named(&[window, before], 0x3f_0010), (104, 0x10));
        // As large as the window, and larger than a buffer.
        let large = ((0x41_0000, 0x40_0000), true, 106);
        assert_eq!(named(&[window, large], 0x41_0004), (102, 0x1_0004));
        assert_eq!(named(&[window, large], 0x80_0004), (106, 0x3f_0004));
        let buffer = ((0x42_0000, 0x1_0000), false, 108);
        assert_eq!(named(&[large, buffer], 0x42_0008), (108, 8));
        assert_eq!(named(&[large, buffer], 0x43_0008), (106, 0x2_0008));
        // A buffer holding part of the page does not take it.
        let part = ((0x3f_8000, 0x10_0000), false, 110);
        assert_eq!(named(&[part, before], 0x3f_8000), (104, 0x8000));
        // Two missed pages' copies: the smaller, as for others.
        let small = ((0x41_0000, 0x1_0000), true, 112);
        assert_eq!(named(&[large, small], 0x41_0004), (112, 4));
    }

    /// A copy longer than a raw view holds is named in pieces: each page
    /// through the pair of the piece it starts in, at that piece's offset,
    /// so every byte of the copy is within a view (through one view, a
    /// 1 GiB in-place section read 0 past 512 MiB).
    #[test]
    fn a_copy_longer_than_a_view_is_named_in_pieces() {
        let (start, len) = (0xa_3600_0000, 1 << 30);
        assert_eq!(pieces(len), vec![(0, RAW_VIEW_LIMIT), (PIECE_STEP, RAW_VIEW_LIMIT), (2 * PIECE_STEP, RAW_VIEW_LIMIT)]);
        assert_eq!(pieces(RAW_VIEW_LIMIT), vec![(0, RAW_VIEW_LIMIT)]);
        assert_eq!(pieces(0x1_0000), vec![(0, 0x1_0000)]);
        let (dwords, _, owner) = table(&[(start, len)], &[vec![10, 12, 14]], 4, &[], &[]);
        assert_eq!(look_up(&dwords, start + 0x10), (10, 0x10));
        assert_eq!(look_up(&dwords, start + PIECE_STEP - 4), (10, PIECE_STEP as u32 - 4));
        assert_eq!(look_up(&dwords, start + PIECE_STEP), (12, 0));
        assert_eq!(look_up(&dwords, start + RAW_VIEW_LIMIT + 0x20), (14, 0x20));
        assert_eq!(look_up(&dwords, start + len - 4), (14, RAW_VIEW_LIMIT as u32 - 4));
        // Every offset a page's entry gives is within its piece's view.
        for at in (start..start + len).step_by(1 << 16) {
            let (pair, off) = look_up(&dwords, at + 0xfffc);
            let piece = [10, 12, 14].iter().position(|&p| p == pair).unwrap();
            assert!(u64::from(off) < pieces(len)[piece].1, "{at:#x}");
        }
        assert!(owner.iter().flatten().all(|&h| h == Holder::Copy(0)));
    }

    /// A world-sized table (copies over many 256 MiB regions, ~128,000
    /// section pages): its fingerprint, and how long building it takes
    /// (`--ignored --nocapture` prints it; one rewrite a frame in a world).
    fn world_table() -> (u64, u64, std::time::Duration) {
        world_table_into(&mut None)
    }

    /// [`world_table`] (the table's fingerprint, then its places'), with
    /// `kept` the memory a rewrite keeps from the last build and no places
    /// (as a rewrite without the misses probe), the build timed alone.
    fn world_table_into(kept: &mut Option<(Scratch, Vec<Option<Holder>>)>) -> (u64, u64, std::time::Duration) {
        use std::hash::{Hash, Hasher};
        let mut copies = Vec::new();
        for i in 0..600u64 {
            copies.push((0x9_0000_0000 + i * 0x41_0000, 0x40_0000));
        }
        for i in 0..300u64 {
            copies.push((0xa_0000_0000 + i * 0x3_0000, 0x1_0000));
        }
        for i in 0..100u64 {
            copies.push((0xb_0000_0000 + i * 0x210_0000, 0x200_0000));
        }
        let missed: Vec<bool> = (0..copies.len()).map(|k| k % 7 == 0).collect();
        let pairs: Vec<Vec<u32>> =
            copies.iter().enumerate().map(|(k, c)| (0..pieces(c.1).len() as u32).map(|p| 200 + 2 * (k as u32 * 8 + p)).collect()).collect();
        let section = [20u32, 22, 24, 26, 28, 30, 32, 34];
        let shown: Vec<Seen> = (0..2000u64)
            .map(|i| Seen {
                start: 0x5_0000_0000 + i * 0x50_0000,
                len: 0x40_0000,
                offset: (i * 0x40_0000) % (1 << 30),
                size: 1 << 30,
                pairs: &section,
                section: (i % 3) as usize,
            })
            .collect();
        let started = std::time::Instant::now();
        let (dwords, blocks, owner, places) = match kept {
            None => table_and_places(&copies, &missed, &pairs, 4, &shown, &[0x3f]),
            Some((scratch, owner)) => {
                let blocks = table_into(&copies, &missed, &[], &pairs, 4, &shown, &[0x3f], scratch, owner, None);
                (scratch.dwords.clone(), blocks, owner.clone(), HashMap::new())
            }
        };
        let took = started.elapsed();
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (dwords, blocks, owner.iter().map(|o| format!("{o:?}")).collect::<Vec<_>>()).hash(&mut h);
        let mut places: Vec<_> = places.into_iter().collect();
        places.sort_unstable();
        let mut p = std::collections::hash_map::DefaultHasher::new();
        places.hash(&mut p);
        (h.finish(), p.finish(), took)
    }

    /// The table and places a world-sized table had before building into
    /// kept memory.
    #[test]
    fn a_world_table_is_what_it_was() {
        assert_eq!(world_table().0, WORLD_TABLE);
        assert_eq!(world_table().1, WORLD_PLACES);
    }

    /// Built again into the memory the last build left, the table is the
    /// same as built afresh.
    #[test]
    fn a_table_built_in_kept_memory_is_the_one_built_afresh() {
        let mut kept = Some(Default::default());
        for _ in 0..2 {
            assert_eq!(world_table_into(&mut kept).0, WORLD_TABLE);
        }
    }

    /// [`world_table`]'s fingerprints.
    const WORLD_TABLE: u64 = 169853891617280510;
    const WORLD_PLACES: u64 = 5768524871182914192;

    #[test]
    #[ignore = "a timing: run with --ignored --nocapture"]
    fn a_world_table_is_built_quickly() {
        let times: Vec<_> = (0..5).map(|_| world_table().2).collect();
        println!("world table built afresh in {times:?}");
        let mut kept = Some(Default::default());
        let times: Vec<_> = (0..5).map(|_| world_table_into(&mut kept).2).collect();
        println!("world table built in kept memory in {times:?}");
    }

    /// Pages of section views no copy holds name their place in the
    /// section (through the piece of its buffer holding it), so a first
    /// read is the title's bytes; pages a copy holds stay the copy's; a
    /// write mark on a section page is a write, dropped while writes there
    /// are not let through.
    #[test]
    fn section_pages_no_copy_holds_name_their_place_in_the_section() {
        let size = 1 << 30;
        // Two 64 KiB views of one section at far-apart offsets, adjacent
        // in title memory, and a third a copy holds.
        let shown = [
            Seen { start: 0x6_3ecc_0000, len: 0x1_0000, offset: 0x393f_0000, size, pairs: &[20, 22, 24], section: 9 },
            Seen { start: 0x6_3ecd_0000, len: 0x1_0000, offset: 0x0012_0000, size, pairs: &[20, 22, 24], section: 9 },
            Seen { start: 0x6_3ece_0000, len: 0x1_0000, offset: 0x0013_0000, size, pairs: &[20, 22, 24], section: 9 },
        ];
        let (dwords, blocks, owner) = table(&[(0x6_3ece_0000, 0x1_0000)], &[vec![102]], 100, &shown, &[]);
        // Offset 0x393f_0000 is past two steps: the third piece's view,
        // from 2 * PIECE_STEP.
        assert_eq!(look_up(&dwords, 0x6_3ecc_0010), (24, (0x393f_0010 - 2 * PIECE_STEP) as u32));
        assert_eq!(look_up(&dwords, 0x6_3ecd_fffc), (20, 0x0012_fffc));
        assert_eq!(look_up(&dwords, 0x6_3ece_0004), (102, 4), "a copy holds it");
        let entry = |a: u64| blocks.iter().position(|&l| l == (a >> 28) as usize).unwrap() * BLOCK + (a >> 16 & 0xFFF) as usize;
        assert_eq!(owner[entry(0x6_3ecc_0000)], Some(Holder::Shown));
        assert_eq!(owner[entry(0x6_3ece_0000)], Some(Holder::Copy(0)));
        assert_eq!(owner[entry(0x6_3ecf_0000)], None);
        let e = entry(0x6_3ecd_0000);
        let l = Layout { copies: Vec::new(), blocks, owner, places: HashMap::new() };
        let mut marks = vec![0u32; (l.blocks.len() * BLOCK).div_ceil(32)];
        marks[e / 32] |= 1 << (e % 32);
        let m = Missed::of(&marks, &l);
        assert!(m.committed.is_empty() && m.uncommitted.is_empty(), "no miss");
        let dropped: &[u64] = if writes_in_place() { &[] } else { &[0x6_3ecd_0000] };
        assert_eq!(m.dropped, dropped, "a write, in place unless dropped");
    }

    /// Copies in more regions than a table has room for: the largest are
    /// named, the rest read as missing; the table fits its buffer.
    #[test]
    fn a_full_table_names_the_largest_copies() {
        let copies: Vec<(u64, u64)> = (0..CAPACITY as u64 + 2).map(|k| (k << 28, 0x1_0000 + k)).collect();
        let pairs: Vec<Vec<u32>> = (0..copies.len() as u32).map(|k| vec![10 + 2 * k]).collect();
        let (dwords, blocks, _) = table(&copies, &pairs, 4, &[], &[]);
        assert_eq!(blocks.len(), CAPACITY + 1);
        assert_eq!(dwords.len(), LEVEL1 + (CAPACITY + 1) * BLOCK * 2);
        assert_eq!(look_up(&dwords, (CAPACITY as u64 + 1) << 28).0, pairs[CAPACITY + 1][0]);
        assert_eq!(look_up(&dwords, 0).0, 4, "the smallest copy is left out");
    }

    /// Reads 4 dwords of title memory at (`lo`, `hi`) through the page
    /// table and the heap's views, as translated shaders do, into `dst`
    /// from byte `at`.
    const SOURCE: &str = r#"
#define RS "DescriptorTable(SRV(t0, numDescriptors=unbounded)), SRV(t0, space=2), UAV(u0), RootConstants(num32BitConstants=3, b0), DescriptorTable(UAV(u0, space=1, numDescriptors=unbounded))"
ByteAddressBuffer views[] : register(t0);
RWByteAddressBuffer written[] : register(u0, space1);
ByteAddressBuffer table : register(t0, space2);
RWByteAddressBuffer dst : register(u0);
cbuffer c : register(b0) { uint lo; uint hi; uint at; }
[RootSignature(RS)]
[numthreads(4, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint a = lo + id.x * 4;
    bool inside = hi < 256;
    uint l1 = inside ? (hi << 4 | a >> 28) : 0;
    uint block = inside ? table.Load(l1 * 4) : 0;
    uint entry = block << 12 | (a >> 16 & 0xFFF);
    uint2 e = table.Load2((4096 + 2 * entry) * 4);
    uint view = e.x & 0x7fffffff;
    uint read;
    if (id.x < 2)
        read = views[NonUniformResourceIndex(view)].Load(a - e.y);
    else
        read = written[NonUniformResourceIndex(view + 1)].Load(a - e.y);
    dst.Store(at + id.x * 4, read);
}
"#;

    fn pipeline() -> (
        windows::Win32::Graphics::Direct3D12::ID3D12RootSignature,
        windows::Win32::Graphics::Direct3D12::ID3D12PipelineState,
    ) {
        use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_ENABLE_UNBOUNDED_DESCRIPTOR_TABLES, D3DCompile};
        use windows::Win32::Graphics::Direct3D::ID3DBlob;
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::core::s;
        let host = crate::host::host().unwrap();
        let (mut code, mut errors): (Option<ID3DBlob>, Option<ID3DBlob>) = (None, None);
        // SAFETY: the source and names outlive the call; the errors are text.
        unsafe {
            let made = D3DCompile(
                SOURCE.as_ptr().cast(),
                SOURCE.len(),
                s!("memory"),
                None,
                None,
                s!("main"),
                s!("cs_5_1"),
                D3DCOMPILE_ENABLE_UNBOUNDED_DESCRIPTOR_TABLES,
                0,
                &mut code,
                Some(&mut errors),
            );
            let text = errors.map(|e| String::from_utf8_lossy(std::slice::from_raw_parts(e.GetBufferPointer().cast::<u8>(), e.GetBufferSize())).into_owned());
            assert!(made.is_ok(), "{text:?}");
        }
        let code = code.unwrap();
        // SAFETY: the blob's own bytes; a compiled shader with its root
        // signature inside.
        unsafe {
            let bytes = std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize());
            let root: ID3D12RootSignature = host.device.CreateRootSignature(0, bytes).unwrap();
            let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: bytes.as_ptr().cast(),
                    BytecodeLength: bytes.len(),
                },
                ..Default::default()
            };
            let pso = host.device.CreateComputePipelineState(&desc).unwrap();
            (root, pso)
        }
    }

    /// What view heap `key`'s table, as last written, names the page of
    /// `address` as.
    fn entry_at(key: usize, address: u64) -> u32 {
        let shared = shared();
        let table = &shared.iter().find(|(k, _)| *k == key).expect("a table").1;
        let dwords = LEVEL1 + table.layout.blocks.len() * BLOCK * 2;
        // SAFETY: the table's mapping, which no submission of ours reads.
        look_up(unsafe { std::slice::from_raw_parts(table.data as *const u32, dwords) }, address).0
    }

    /// A copy's (first) views, in view heap `key`'s table.
    fn pair_of(key: usize, copy: &Arc<Shadow>) -> Option<u32> {
        shared()
            .iter()
            .find(|(k, _)| *k == key)?
            .1
            .pairs
            .get(&(Arc::as_ptr(copy) as usize))?
            .first()
            .copied()
    }

    /// Two lists of a submission read title memory through one page table;
    /// the copies' views stay where they are for later lists and
    /// submissions, also when another copy comes; none takes a per-draw
    /// dynamic slot.
    #[test]
    fn lists_share_a_table_and_copies_keep_their_views() {
        let _tables = tables();
        use crate::watch::PAGE;
        let (Some(host), Some(views)) = (crate::host::host(), heap()) else {
            return; // no host GPU here
        };
        let (root, pso) = pipeline();
        let (out, at) = host.shared_buffer(256).unwrap();
        // SAFETY: a live buffer.
        let out_gpu = unsafe { out.GetGPUVirtualAddress() };
        // Title memory (below 2^40, as the runtime places it): 1, 2 and
        // (from the second submission on) 1 page, write-watched as its pools.
        let pool = |pages: usize| -> usize {
            use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
            (0..256u64)
                .map(|k| 0x40_0000_0000 + (k << 28))
                // SAFETY: a fresh allocation where nothing is mapped, or none.
                .map(|hint| unsafe { VirtualAlloc(hint as *const _, pages * PAGE, MEM_RESERVE | MEM_COMMIT | crate::watch::tests::MEM_WRITE_WATCH, PAGE_READWRITE) } as usize)
                .find(|&p| p != 0)
                .expect("memory below 2^40")
        };
        let memory = [pool(1), pool(2), pool(1)];
        let copy = |p: usize, pages: usize| {
            crate::shadow::register(p, p as u64, (pages * PAGE) as u64);
            crate::shadow::find(p as u64, (pages * PAGE) as u64).unwrap()
        };
        let (a, b) = (copy(memory[0], 1), copy(memory[1], 2));
        let lists = [host.new_list().unwrap(), host.new_list().unwrap()];
        // Each list reads 4 dwords at its address into its 16 bytes of `out`.
        let record = |reads: [usize; 2]| -> Vec<Map> {
            let maps: Vec<Map> = lists.iter().map(|l| bind(l, OURS).expect("a page table")).collect();
            for (k, (list, &address)) in lists.iter().zip(&reads).enumerate() {
                let constants = [address as u32, (address >> 32) as u32, 16 * k as u32];
                // SAFETY: an open list, live objects of ours.
                unsafe {
                    list.list.SetDescriptorHeaps(&[Some(views.heap.clone())]);
                    list.list.SetComputeRootSignature(&root);
                    list.list.SetComputeRootDescriptorTable(0, views.gpu(0));
                    list.list.SetComputeRootShaderResourceView(1, maps[k].table);
                    list.list.SetComputeRootUnorderedAccessView(2, out_gpu);
                    list.list.SetComputeRoot32BitConstants(3, 3, constants.as_ptr().cast(), 0);
                    list.list.SetComputeRootDescriptorTable(4, views.gpu(0));
                    list.list.SetPipelineState(&pso);
                    list.list.Dispatch(1, 1, 1);
                }
                list.close();
            }
            maps
        };
        // The title writes after recording, before submitting.
        let fill = |p: usize, base: u32| {
            for k in 0..4 {
                // SAFETY: our pool (a guarded page faults into the handler).
                unsafe { (p as *mut u32).add(k).write_volatile(base + k as u32) };
            }
        };
        let read = || -> Vec<u32> {
            // SAFETY: the mapped output, the GPU done with it.
            unsafe { std::slice::from_raw_parts(at.cast::<u32>(), 8).to_vec() }
        };
        let maps = record([memory[0] + 16, memory[1] + PAGE]);
        assert_eq!(maps[0].table, maps[1].table, "one table for the heap");
        assert_ne!(maps[0].dirty, maps[1].dirty, "a bitmap per list");
        fill(memory[0] + 16, 0x100);
        fill(memory[1] + PAGE, 0x200);
        host.execute(&[&lists[0], &lists[1]]);
        assert_eq!(read(), [0x100, 0x101, 0x102, 0x103, 0x200, 0x201, 0x202, 0x203]);
        let pairs = (pair_of(OURS, &a).unwrap(), pair_of(OURS, &b).unwrap());
        assert_eq!(entry_at(OURS, memory[0] as u64), pairs.0, "a host copy takes writes");
        // Pairs take slots past the (at least 2^16) dynamic ones where the heap has room.
        let past = crate::memory::heap().map_or(0, |h| h.count() + (1 << 16));
        assert!(pairs.0 >= past && pairs.1 >= past, "past the dynamic slots ({past}): {pairs:?}");
        // A second submission, after a third copy came.
        let c = copy(memory[2], 1);
        for list in &lists {
            list.reset();
        }
        record([memory[2] + 32, memory[0] + 16]);
        fill(memory[2] + 32, 0x300);
        fill(memory[0] + 16, 0x400);
        host.execute(&[&lists[0], &lists[1]]);
        assert_eq!(read(), [0x300, 0x301, 0x302, 0x303, 0x400, 0x401, 0x402, 0x403]);
        assert_eq!((pair_of(OURS, &a).unwrap(), pair_of(OURS, &b).unwrap()), pairs, "views kept");
        assert!(pair_of(OURS, &c).is_some());
        for (&p, copy) in memory.iter().zip([a, b, c]) {
            crate::shadow::unregister(p, p as u64);
            drop(copy);
        }
    }

    /// Page tables name the copy that root views of the same memory use,
    /// also where missed pages there got a copy first: passes of one list
    /// that reach it either way see each other's writes. Around it, missed
    /// pages keep their copy.
    #[test]
    fn a_window_takes_its_pages_from_a_missed_pages_copy() {
        let _tables = tables();
        const WINDOW: u64 = 4 << 20;
        let (Some(host), Some(_)) = (crate::host::host(), heap()) else {
            println!("skipped: no host GPU");
            return;
        };
        // Write-watched as the runtime's, below 2^40, owning the three
        // windows used. Leaked, as the copies outlive the test.
        let base = {
            use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
            let flags = MEM_RESERVE | MEM_COMMIT | crate::watch::tests::MEM_WRITE_WATCH;
            (0..256u64)
                .map(|k| 0x44_0000_0000 + (k << 28))
                // SAFETY: a fresh allocation where nothing is mapped, or none.
                .map(|hint| unsafe { VirtualAlloc(hint as *const _, 3 * WINDOW as usize, flags, PAGE_READWRITE) } as u64)
                .find(|&p| p != 0)
                .expect("memory below 2^40")
        };
        let at = base.next_multiple_of(WINDOW);
        // Missed pages from a page before a window's start into it.
        let first = at + WINDOW - (1 << 16);
        let missed = crate::shadow::cover(first, 4 << 16).expect("the missed pages' copy");
        assert_eq!(missed.range(), (first, 4 << 16));
        let named = |address: u64| {
            let list = host.new_list().unwrap();
            bind(&list, OURS).expect("a page table");
            list.close();
            host.execute(&[&list]);
            entry_at(OURS, address)
        };
        assert_eq!(Some(named(at + WINDOW)), pair_of(OURS, &missed), "before a root view");
        // As a root view there finds its copy.
        let window = crate::shadow::find(at + WINDOW, 1).expect("a window");
        assert_eq!(window.range(), (at + WINDOW, WINDOW));
        assert_eq!(Some(named(at + WINDOW)), pair_of(OURS, &window), "after it");
        assert_eq!(Some(entry_at(OURS, at + WINDOW + (3 << 16))), pair_of(OURS, &window), "past the missed pages");
        assert_eq!(Some(entry_at(OURS, first)), pair_of(OURS, &missed), "outside the window");
    }

    /// Page tables say that writes to an in-place copy are dropped, and both
    /// its views read title memory: loads of memory a program also writes
    /// go through the second.
    #[test]
    fn an_in_place_copy_is_read_through_both_views() {
        let _tables = tables();
        use crate::caps::ExistingHeaps;
        use crate::inplace::FORM;
        use crate::watch::PAGE;
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFileEx, PAGE_READWRITE};
        let (Some(host), Some(views)) = (crate::host::host(), heap()) else {
            eprintln!("skipped: no host GPU");
            return;
        };
        if host.caps.existing_heaps == ExistingHeaps::None {
            eprintln!("skipped: the device opens no existing memory");
            return;
        }
        let len = 32 * PAGE;
        // SAFETY: a pagefile section of ours, mapped where nothing is (below
        // 2^40, as the runtime maps the title's); the view keeps it.
        let base = unsafe {
            let section = CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, len as u32, std::ptr::null());
            assert!(!section.is_null());
            let base = (0..256u64)
                .map(|k| 0x42_0000_0000 + (k << 28))
                .map(|hint| MapViewOfFileEx(section, FILE_MAP_WRITE, 0, 0, len, hint as *const _).Value as usize)
                .find(|&at| at != 0);
            CloseHandle(section);
            base.expect("room below 2^40")
        };
        for d in 0..4 {
            // SAFETY: our view.
            unsafe { ((base + 32) as *mut u32).add(d).write_volatile(0x600 + d as u32) };
        }
        FORM.set(Some(ExistingHeaps::Part));
        let copy = crate::shadow::cover(base as u64, 1 << 16).expect("a copy");
        FORM.set(None);
        assert!(copy.is_in_place());
        let (root, pso) = pipeline();
        let (out, at) = host.shared_buffer(256).unwrap();
        let list = host.new_list().unwrap();
        let map = bind(&list, OURS).expect("a page table");
        let constants = [(base + 32) as u32, (base >> 32) as u32, 0];
        // SAFETY: an open list, live objects of ours.
        unsafe {
            list.list.SetDescriptorHeaps(&[Some(views.heap.clone())]);
            list.list.SetComputeRootSignature(&root);
            list.list.SetComputeRootDescriptorTable(0, views.gpu(0));
            list.list.SetComputeRootShaderResourceView(1, map.table);
            list.list.SetComputeRootUnorderedAccessView(2, out.GetGPUVirtualAddress());
            list.list.SetComputeRoot32BitConstants(3, 3, constants.as_ptr().cast(), 0);
            list.list.SetComputeRootDescriptorTable(4, views.gpu(0));
            list.list.SetPipelineState(&pso);
            list.list.Dispatch(1, 1, 1);
        }
        list.close();
        host.execute(&[&list]);
        // SAFETY: the mapped output, the GPU done with it.
        let got = unsafe { std::slice::from_raw_parts(at.cast::<u32>(), 4).to_vec() };
        assert_eq!(got, [0x600, 0x601, 0x602, 0x603]);
        let slot = pair_of(OURS, &copy).expect("the copy's views");
        if !writes_in_place() {
            assert_eq!(entry_at(OURS, base as u64), slot | MEMORY_DROPS_WRITES);
        }
        crate::shadow::let_go(base as u64, len as u64);
        drop(copy);
        // The table may name the copy until the next submission: the view
        // stays mapped.
    }

    /// Title memory the runtime maps from a section, page by page at
    /// offsets far apart (as physical pages), reads the title's bytes
    /// through the page table on a shader's first access, with no copy of
    /// it made: the table names each page at its place in the section
    /// (problem `memory-misses`: such first reads were zeros).
    #[test]
    fn a_first_read_of_section_memory_is_the_titles() {
        let _tables = tables();
        use crate::caps::ExistingHeaps;
        use crate::watch::PAGE;
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFileEx, PAGE_READWRITE, UnmapViewOfFile};
        let (Some(host), Some(views)) = (crate::host::host(), heap()) else {
            eprintln!("skipped: no host GPU");
            return;
        };
        if host.caps.existing_heaps == ExistingHeaps::None {
            eprintln!("skipped: the device opens no existing memory");
            return;
        }
        let size = 4 * PAGE;
        // SAFETY: a pagefile section of ours.
        let section = unsafe { CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, size as u32, std::ptr::null()) };
        assert!(!section.is_null());
        // Two adjacent title pages showing section pages 3 and 1, below 2^40.
        let base = (0..256u64)
            .map(|k| 0x41_0000_0000 + (k << 28))
            .find(|&hint| {
                // SAFETY: maps our section where nothing is mapped, or fails.
                let a = unsafe { MapViewOfFileEx(section, FILE_MAP_WRITE, 0, 3 * PAGE as u32, PAGE, hint as *const _) }.Value;
                if a.is_null() {
                    return false;
                }
                // SAFETY: as above, the next page.
                let b = unsafe { MapViewOfFileEx(section, FILE_MAP_WRITE, 0, PAGE as u32, PAGE, (hint + PAGE as u64) as *const _) }.Value;
                if b.is_null() {
                    // SAFETY: the view just mapped.
                    unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: a }) };
                    return false;
                }
                true
            })
            .expect("room below 2^40") as usize;
        // A name the process never gives another section.
        let id = 0x7e57_5ec7;
        crate::inplace::title_memory_section(base, PAGE, id, section as isize, size as u64, 3 * PAGE as u64);
        crate::inplace::title_memory_section(base + PAGE, PAGE, id, section as isize, size as u64, PAGE as u64);
        // SAFETY: our handle; the registry holds its own.
        unsafe { CloseHandle(section) };
        for (k, page) in [base + 32, base + PAGE + 48].into_iter().enumerate() {
            for d in 0..4 {
                // SAFETY: our views.
                unsafe { (page as *mut u32).add(d).write_volatile(0x500 + 0x10 * k as u32 + d as u32) };
            }
        }
        assert!(crate::shadow::for_tables().iter().all(|c| {
            let (s, n) = c.range();
            s + n <= base as u64 || s >= (base + 2 * PAGE) as u64
        }), "no copy holds the views");
        let (root, pso) = pipeline();
        let (out, at) = host.shared_buffer(256).unwrap();
        // SAFETY: a live buffer.
        let out_gpu = unsafe { out.GetGPUVirtualAddress() };
        let lists = [host.new_list().unwrap(), host.new_list().unwrap()];
        let maps: Vec<Map> = lists.iter().map(|l| bind(l, OURS).expect("a page table")).collect();
        for (k, (list, address)) in lists.iter().zip([base + 32, base + PAGE + 48]).enumerate() {
            let constants = [address as u32, (address >> 32) as u32, 16 * k as u32];
            // SAFETY: an open list, live objects of ours.
            unsafe {
                list.list.SetDescriptorHeaps(&[Some(views.heap.clone())]);
                list.list.SetComputeRootSignature(&root);
                list.list.SetComputeRootDescriptorTable(0, views.gpu(0));
                list.list.SetComputeRootShaderResourceView(1, maps[k].table);
                list.list.SetComputeRootUnorderedAccessView(2, out_gpu);
                list.list.SetComputeRoot32BitConstants(3, 3, constants.as_ptr().cast(), 0);
                list.list.SetComputeRootDescriptorTable(4, views.gpu(0));
                list.list.SetPipelineState(&pso);
                list.list.Dispatch(1, 1, 1);
            }
            list.close();
        }
        host.execute(&[&lists[0], &lists[1]]);
        // SAFETY: the mapped output, the GPU done with it.
        let got = unsafe { std::slice::from_raw_parts(at.cast::<u32>(), 8).to_vec() };
        assert_eq!(got, [0x500, 0x501, 0x502, 0x503, 0x510, 0x511, 0x512, 0x513]);
        if !writes_in_place() {
            assert_ne!(entry_at(OURS, base as u64) & MEMORY_DROPS_WRITES, 0, "writes to section pages are dropped");
        }
        let own = crate::inplace::own_view_of(id) as u64;
        assert!(own >= 1 << 40, "our view of the section ({own:#x}) is out of the title's reach");
        crate::inplace::forget(base as u64, 2 * PAGE as u64);
        for page in [base, base + PAGE] {
            // SAFETY: our views; the table no longer names them.
            unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: page as *mut _ }) };
        }
    }
}
