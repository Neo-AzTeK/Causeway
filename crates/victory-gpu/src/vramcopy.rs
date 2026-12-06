//! Host copies of title buffers in video memory (`VICTORY_PROBE_VRAM_COPIES`,
//! default `large`: copies of 16 MiB and more, and copies made for shaders'
//! writes, `crate::shadow::for_writes`), so shaders do not reach them in
//! system memory over the bus (`docs/memory.md`, H6.1 and step 2;
//! `docs/TODO/frame-100ms.md`): the card's stores there cost far more than
//! its loads.
//!
//! A copy made while the budget has room for it ([`crate::vram::room_for_copy`]:
//! idle textures are lowered first, textures shaders read keep room) gets a
//! buffer in video memory that every view and address of it uses. Its system
//! memory buffer stays the CPU's side: refreshes write there as before, and
//! each range they write is copied to video memory by one list that runs
//! first in the submission. What shaders write comes back before a copy-
//! back reads the system buffer ([`fetch_all`], from `shadow::bring_back_due`
//! in one list, and `Shadow::bring_back`), so copy-back works as for any
//! copy. Copies of single views
//! (`shadow::exact`) stay in system memory.
//!
//! shortcut: placement is decided when a copy is made, whichever use made
//! it (mostly a read): copies shaders write do not go first, and a copy
//! never moves (its views hold its address).

use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

/// Where copies go, read once from `VICTORY_PROBE_VRAM_COPIES`.
#[derive(Clone, Copy)]
struct Mode {
    /// Copies get a buffer in video memory at all.
    on: bool,
    /// Past the budget too (`force`).
    force: bool,
    /// The least size of a copy placed there.
    least: u64,
    /// Copies made for shaders' writes go there whatever their size.
    written: bool,
}

/// The default, `large`: copies of 16 MiB and more, and copies made for
/// shaders' writes, within the budget. A replay of a world frame put the
/// GPU gain of copies in video memory there, and a run saved ~80-120 ms of
/// GPU a frame with the large ones (`docs/TODO/frame-100ms.md`); the
/// buffers the card wrote, on the card in a replay, took the frame from
/// ~1,375 to ~910 ms. Other small copies make no uploads or bring-backs.
/// `size` places by size alone, `0` turns it off, `1` places every copy,
/// `force` every copy past the budget too. Tests take off unless the
/// variable is set, so a test's copies stay where it put them.
fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let large = Mode { on: true, force: false, least: 16 << 20, written: true };
        let off = Mode { on: false, force: false, least: 0, written: false };
        match std::env::var("VICTORY_PROBE_VRAM_COPIES").as_deref() {
            Ok("0") => off,
            Ok("size") => Mode { written: false, ..large },
            Ok("1") => Mode { least: 0, ..large },
            Ok("force") => Mode { on: true, force: true, least: 0, written: true },
            Err(_) if cfg!(test) => off,
            _ => large,
        }
    })
}

impl Mode {
    /// Whether a copy of `size` bytes, made for shaders' writes or not
    /// (`written`), goes to video memory (the budget apart).
    fn places(self, size: u64, written: bool) -> bool {
        self.on && (size >= self.least || (written && self.written))
    }
}

/// Whether copies go in video memory.
pub(crate) fn wanted() -> bool {
    mode().on
}

/// A buffer of `size` bytes in video memory that shaders read and write,
/// for a copy whose system buffer is as large; none when placement is off,
/// the copy is under its least size and not made for shaders' writes
/// (`written`), the budget has no room for it (unless `force`: past the
/// budget, the system pages host textures out instead) or the host
/// refuses.
pub(crate) fn twin(size: u64, written: bool) -> Option<ID3D12Resource> {
    #[cfg(test)]
    let mode = if tests::TWIN_HERE.get() { Mode { on: true, force: true, least: 0, written: true } } else { mode() };
    #[cfg(not(test))]
    let mode = mode();
    if !mode.places(size, written) {
        return None;
    }
    let force = mode.force;
    if !(force || crate::vram::room_for_copy(size)) {
        let mut n = KEPT.lock().unwrap_or_else(|e| e.into_inner());
        n.0 += 1;
        n.1 += size;
        if n.0.is_power_of_two() {
            tracing::info!("video-memory copies (probe): {} kept in system memory by the budget, {} MB", n.0, n.1 >> 20);
        }
        return None;
    }
    let host = crate::host::host()?;
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: plain creation; committed buffers start zeroed.
    let made = unsafe {
        host.device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut buffer)
    };
    match made {
        Ok(()) => {
            let mut n = TWINS.lock().unwrap_or_else(|e| e.into_inner());
            n.0 += 1;
            n.1 += size;
            if n.0.is_power_of_two() {
                tracing::info!("video-memory copies (probe): {} made, {} MB", n.0, n.1 >> 20);
            }
            buffer
        }
        Err(e) => {
            tracing::warn!(error = %e, size, "no video-memory copy (probe): stays in system memory");
            None
        }
    }
}

/// Title memory ranges: (start, length).
type Ranges = std::collections::HashSet<(u64, u64)>;

/// The written list: its file and the ranges in it.
static LIST: OnceLock<(std::path::PathBuf, Mutex<Ranges>)> = OnceLock::new();

/// Keeps the written list in `file`: the title memory ranges of copies
/// shaders were seen writing in system memory, one `<start> <length>` line
/// each (hexadecimal), appended as they are seen (a run killed at any time
/// keeps what it saw; a line cut short is skipped). A copy made later of a
/// range in it, in this run or the next, goes to video memory as one made
/// for shaders' writes ([`remembered`]). The title's addresses repeat from
/// run to run (the BVH copies of three recordings were at the same ones).
pub(crate) fn use_written_list(file: std::path::PathBuf) {
    let ranges = std::fs::read_to_string(&file).map(|t| parse(&t)).unwrap_or_default();
    if !ranges.is_empty() {
        let bytes: u64 = ranges.iter().map(|r| r.1).sum();
        tracing::info!("video-memory copies (probe): {} written copies remembered, {} MB", ranges.len(), bytes >> 20);
    }
    let in_place = file.with_file_name("written-in-place.txt");
    let _ = LIST.set((file, Mutex::new(ranges)));
    let ranges = std::fs::read_to_string(&in_place).map(|t| parse(&t)).unwrap_or_default();
    if !ranges.is_empty() {
        let bytes: u64 = ranges.iter().map(|r| r.1).sum();
        tracing::info!("video-memory copies (probe): {} ranges written in place remembered, {} MB", ranges.len(), bytes >> 20);
    }
    let _ = IN_PLACE.set((in_place, Mutex::new(ranges)));
}

/// The in-place list: `written-in-place.txt` beside the written list, the
/// ranges shaders' views were seen writing in title memory the GPU used in
/// place (a section, cacheable system memory, where the card's stores cost
/// ~100 times more than in video memory; `docs/TODO/frame-100ms.md`), one
/// `<start> <length>` line each as the written list. A buffer or window
/// over one of them is copied instead, in video memory, in this run or
/// the next ([`written_in_place_over`]).
static IN_PLACE: OnceLock<(std::path::PathBuf, Mutex<Ranges>)> = OnceLock::new();

/// Shaders' views write `[start, start + len)` of title memory used in
/// place: into the in-place list, once.
pub(crate) fn wrote_in_place(start: u64, len: u64) {
    if len > 0 && let Some(list) = IN_PLACE.get() {
        append(list, start, len);
    }
}

/// Whether the in-place list holds a range overlapping `[start, start +
/// len)`: a copy of it is made instead of using it in place, and in video
/// memory.
pub(crate) fn written_in_place_over(start: u64, len: u64) -> bool {
    mode().written && IN_PLACE.get().is_some_and(|(_, l)| overlaps(&l.lock().unwrap_or_else(|e| e.into_inner()), start, len))
}

/// Whether a range of `ranges` overlaps `[start, start + len)`.
fn overlaps(ranges: &Ranges, start: u64, len: u64) -> bool {
    let end = start.saturating_add(len);
    ranges.iter().any(|&(a, n)| a < end && start < a.saturating_add(n))
}

/// The ranges of a written list's text.
fn parse(text: &str) -> Ranges {
    text.lines()
        .filter_map(|l| {
            let (a, b) = l.split_once(' ')?;
            Some((u64::from_str_radix(a, 16).ok()?, u64::from_str_radix(b.trim(), 16).ok()?))
        })
        .collect()
}

/// Whether an earlier look saw shaders write a copy of `[start, start +
/// len)` in system memory (the written list).
pub(crate) fn remembered(start: u64, len: u64) -> bool {
    mode().written
        && LIST.get().is_some_and(|(_, l)| l.lock().unwrap_or_else(|e| e.into_inner()).contains(&(start, len)))
}

/// Puts `[start, start + len)` into the written list, once.
fn remember(start: u64, len: u64) {
    if let Some(list) = LIST.get() {
        append(list, start, len);
    }
}

/// Puts `[start, start + len)` into a list and its file, once.
fn append((file, list): &(std::path::PathBuf, Mutex<Ranges>), start: u64, len: u64) {
    if !list.lock().unwrap_or_else(|e| e.into_inner()).insert((start, len)) {
        return;
    }
    use std::io::Write;
    let line = format!("{start:x} {len:x}
");
    let wrote = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
        .and_then(|mut f| f.write_all(line.as_bytes()));
    if let Err(e) = wrote {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!(error = %e, file = %file.display(), "written copies not kept for later runs"));
    }
}

/// Video-memory copies made so far, and their bytes.
static TWINS: Mutex<(u64, u64)> = Mutex::new((0, 0));

/// Copies the budget kept in system memory so far, and their bytes.
static KEPT: Mutex<(u64, u64)> = Mutex::new((0, 0));

/// Copies shaders were seen writing, and their bytes: in video memory, in
/// system memory.
static WRITTEN: Mutex<[(u64, u64); 2]> = Mutex::new([(0, 0); 2]);

/// Shaders write a copy of `[start, start + len)` (once per copy): in video
/// memory (`video`) or system memory, where its place was fixed when it was
/// made. One in system memory goes into the written list
/// ([`use_written_list`]) for later runs.
pub(crate) fn written(video: bool, start: u64, len: u64) {
    if !video {
        remember(start, len);
    }
    let mut w = WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
    let n = &mut w[usize::from(!video)];
    n.0 += 1;
    n.1 += len;
    if n.0.is_power_of_two() {
        tracing::info!(
            "copies shaders write (probe): {} in video memory ({} MB), {} in system memory ({} MB)",
            w[0].0,
            w[0].1 >> 20,
            w[1].0,
            w[1].1 >> 20
        );
    }
}

/// One range to bring to video memory: (destination, source, offset, bytes).
type Range = (ID3D12Resource, ID3D12Resource, u64, u64);

/// Ranges written to system buffers since the last submission.
static DUE: Mutex<Vec<Range>> = Mutex::new(Vec::new());

/// A refresh wrote `n` bytes at `offset` of `from` (system memory), whose
/// copy shaders use in `to` (video memory).
pub(crate) fn copied(to: &ID3D12Resource, from: &ID3D12Resource, offset: u64, n: u64) {
    if n > 0 {
        DUE.lock().unwrap_or_else(|e| e.into_inner()).push((to.clone(), from.clone(), offset, n));
    }
}

/// The list and allocator the copies are recorded in, and the ranges of the
/// last recording, held until the next (one submission runs at a time, and
/// is waited for before the next is prepared: their buffers live while it
/// may run).
struct Recorder {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    running: Vec<Range>,
}

// SAFETY: D3D12 objects are free-threaded; used under the mutex only.
unsafe impl Send for Recorder {}

static RECORDER: Mutex<Option<Recorder>> = Mutex::new(None);

/// At submission, after every refresh: a closed list that copies the ranges
/// due to video memory, to run before the title's lists; none when nothing
/// is due.
pub(crate) fn list(device: &ID3D12Device) -> Option<ID3D12CommandList> {
    let due = std::mem::take(&mut *DUE.lock().unwrap_or_else(|e| e.into_inner()));
    let mut recorder = RECORDER.lock().unwrap_or_else(|e| e.into_inner());
    if due.is_empty() {
        if let Some(r) = recorder.as_mut() {
            r.running.clear();
        }
        return None;
    }
    if recorder.is_none() {
        // SAFETY: plain creation; the list is closed until recorded.
        let made = unsafe {
            device.CreateCommandAllocator::<ID3D12CommandAllocator>(D3D12_COMMAND_LIST_TYPE_DIRECT).and_then(|allocator| {
                let list: ID3D12GraphicsCommandList =
                    device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
                list.Close()?;
                Ok(Recorder { allocator, list, running: Vec::new() })
            })
        };
        match made {
            Ok(r) => *recorder = Some(r),
            Err(e) => {
                tracing::warn!(error = %e, "no list for video-memory copies (probe)");
                return None;
            }
        }
    }
    let r = recorder.as_mut()?;
    let bytes: u64 = due.iter().map(|d| d.3).sum();
    // SAFETY: the last submission that used the list has run (each is
    // waited for); ranges are inside both buffers (cut to the copy).
    let recorded = unsafe {
        r.allocator.Reset().and_then(|()| r.list.Reset(&r.allocator, None)).and_then(|()| {
            for (to, from, offset, n) in &due {
                r.list.CopyBufferRegion(to, *offset, from, *offset, *n);
            }
            r.list.Close()
        })
    };
    r.running = due;
    COPIED.fetch_add(bytes, Relaxed);
    match recorded {
        Ok(()) => windows::core::Interface::cast(&r.list).ok(),
        Err(e) => {
            tracing::warn!(error = %e, "video-memory copies not recorded (probe)");
            None
        }
    }
}

/// A copy queue, list and fence for [`fetch`].
struct Fetcher {
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    value: u64,
    event: windows::Win32::Foundation::HANDLE,
}

// SAFETY: D3D12 objects and an event handle; used under the mutex only.
unsafe impl Send for Fetcher {}

static FETCHER: Mutex<Option<Fetcher>> = Mutex::new(None);

use crate::shadow::Back;

/// One range to bring back: (system buffer, video-memory buffer, offset,
/// bytes, what for).
pub(crate) type Part<'a> = (&'a ID3D12Resource, &'a ID3D12Resource, u64, u64, Back);

/// Copy-backs of one submission so far: a copy brings back a byte once per
/// copy-back (`Shadow::bring_back`), since its system buffer takes the
/// title's bytes after the first.
static BACKS: AtomicU64 = AtomicU64::new(0);

/// Before a submission's copy-backs: what copies brought back before is
/// due again.
pub(crate) fn begin_back() {
    BACKS.fetch_add(1, Relaxed);
}

/// The current copy-back, as [`begin_back`] counts them.
pub(crate) fn backs() -> u64 {
    BACKS.load(Relaxed)
}

/// After a submission ran, before its copy-backs read a copy's system
/// buffer: brings `n` bytes at `offset` of `from` (video memory, where its
/// shaders wrote) into `to` (the system buffer `data` maps), and waits.
/// False when it could not (the system buffer keeps its older bytes).
#[cfg(test)]
pub(crate) fn fetch(to: &ID3D12Resource, from: &ID3D12Resource, offset: u64, n: u64) -> bool {
    fetch_all(&[(to, from, offset, n, Back::Range)])
}

/// [`fetch`] for every part, in one list and one wait.
pub(crate) fn fetch_all(parts: &[Part<'_>]) -> bool {
    use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
    let n: u64 = parts.iter().map(|p| p.3).sum();
    if n == 0 {
        return true;
    }
    let Some(host) = crate::host::host() else {
        return false;
    };
    let mut fetcher = FETCHER.lock().unwrap_or_else(|e| e.into_inner());
    if fetcher.is_none() {
        // SAFETY: plain creation; the list is closed until recorded.
        let made = unsafe {
            (|| -> windows::core::Result<Fetcher> {
                let kind = D3D12_COMMAND_LIST_TYPE_COPY;
                let queue: ID3D12CommandQueue =
                    host.device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: kind, ..Default::default() })?;
                let allocator: ID3D12CommandAllocator = host.device.CreateCommandAllocator(kind)?;
                let list: ID3D12GraphicsCommandList = host.device.CreateCommandList(0, kind, &allocator, None)?;
                list.Close()?;
                let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
                let event = CreateEventW(None, false, false, None)?;
                Ok(Fetcher { queue, allocator, list, fence, value: 0, event })
            })()
        };
        match made {
            Ok(f) => *fetcher = Some(f),
            Err(e) => {
                tracing::warn!(error = %e, "no queue to bring shader writes back from video memory");
                return false;
            }
        }
    }
    let Some(f) = fetcher.as_mut() else {
        return false;
    };
    f.value += 1;
    // SAFETY: the last fetch was waited for; both buffers are buffers in
    // the common state between submissions (they decay to it), the ranges
    // inside both (the copy's).
    let done = unsafe {
        f.allocator
            .Reset()
            .and_then(|()| f.list.Reset(&f.allocator, None))
            .and_then(|()| {
                for &(to, from, offset, n, _) in parts {
                    if n > 0 {
                        f.list.CopyBufferRegion(to, offset, from, offset, n);
                    }
                }
                f.list.Close()
            })
            .and_then(|()| windows::core::Interface::cast::<ID3D12CommandList>(&f.list))
            .and_then(|list| {
                f.queue.ExecuteCommandLists(&[Some(list)]);
                f.queue.Signal(&f.fence, f.value)
            })
            .and_then(|()| f.fence.SetEventOnCompletion(f.value, f.event))
            .map(|()| WaitForSingleObject(f.event, INFINITE))
    };
    match done {
        Ok(_) => {
            for &(.., n, kind) in parts {
                FETCHED[kind as usize].fetch_add(n, Relaxed);
            }
            WAITS.fetch_add(1, Relaxed);
            true
        }
        Err(e) => {
            tracing::warn!(error = %e, n, "shader writes not brought back from video memory");
            false
        }
    }
}

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Bytes [`fetch_all`] brought back since the last [`log`], by [`Back`].
static FETCHED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Lists [`fetch_all`] ran and waited for since the last [`log`].
static WAITS: AtomicU64 = AtomicU64::new(0);

/// Bytes copied to video memory since the last [`log`].
static COPIED: AtomicU64 = AtomicU64::new(0);

/// Logs the bytes copied to video memory and brought back per frame over
/// `frames`.
pub(crate) fn log(frames: f64) {
    let bytes = COPIED.swap(0, Relaxed);
    let back = FETCHED.each_ref().map(|f| f.swap(0, Relaxed));
    let waits = WAITS.swap(0, Relaxed);
    if wanted() && frames > 0.0 {
        let mb = |b: u64| b as f64 / frames / 1e6;
        tracing::info!(
            "video-memory copies (probe): {:.1} MB copied per frame, {:.1} MB of shader writes brought back              ({:.1} declared ranges, {:.1} view-marked pages, {:.1} page-table pages) in {:.1} waits",
            mb(bytes),
            mb(back.iter().sum()),
            mb(back[Back::Range as usize]),
            mb(back[Back::Marked as usize]),
            mb(back[Back::Page as usize]),
            waits as f64 / frames
        );
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{Mode, Ranges, overlaps};

    #[test]
    fn ranges_written_in_place_cover_what_overlaps_them() {
        let ranges: Ranges = [(0x5_0010_0000, 0x1000)].into();
        assert!(overlaps(&ranges, 0x5_0000_0000, 0x10_0001));
        assert!(overlaps(&ranges, 0x5_0010_0fff, 1));
        assert!(!overlaps(&ranges, 0x5_0000_0000, 0x10_0000));
        assert!(!overlaps(&ranges, 0x5_0010_1000, 0x1000));
        assert!(!overlaps(&Ranges::default(), 0, u64::MAX));
    }

    #[test]
    fn a_written_list_reads_its_whole_lines() {
        let ranges = super::parse("9680000000 400000
12 10000
zz 1
968c0");
        assert_eq!(ranges.len(), 2);
        assert!(ranges.contains(&(0x96_8000_0000, 0x40_0000)));
        assert!(ranges.contains(&(0x12, 0x1_0000)));
    }

    #[test]
    fn written_copies_are_placed_whatever_their_size() {
        let large = Mode { on: true, force: false, least: 16 << 20, written: true };
        assert!(large.places(4 << 20, true));
        assert!(!large.places(4 << 20, false));
        assert!(large.places(16 << 20, false));
        let size = Mode { written: false, ..large };
        assert!(!size.places(4 << 20, true));
        assert!(size.places(32 << 20, true));
        let off = Mode { on: false, force: false, least: 0, written: false };
        assert!(!off.places(32 << 20, true));
    }

    thread_local! {
        /// Copies made on this thread get a buffer in video memory, past
        /// the budget (tests only: other tests' threads keep theirs).
        pub(crate) static TWIN_HERE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
}
