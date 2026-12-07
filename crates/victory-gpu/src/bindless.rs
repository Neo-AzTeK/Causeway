//! Views shaders reach through the resource heap itself. The title is largely bindless: its
//! shaders load descriptors at indices they take from root constants or
//! memory (`HostShader::heap`), so no draw names the views it reads. Every
//! view the title writes into a shader-visible heap gets its host view when
//! it is written (`descriptor::host`), and each heap keeps here what its
//! slots view that title memory feeds: ranges of host buffer copies, and
//! textures whose contents the title writes. A submission whose lists run
//! such shaders first brings all of them up to date (what changed since,
//! `crate::watch`).

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use crate::descriptor::View;
use crate::host::HostList;
use crate::object::This;
use crate::shadow::Shadow;

/// What a title heap slot views that title memory feeds.
#[derive(Clone)]
enum Seen {
    /// `len` bytes at `address` of a buffer's host copy; unordered access.
    Buffer(Arc<Shadow>, u64, u64, bool),
    /// A title texture (resource object) with a host texture: uploaded if
    /// the title writes its contents, kept resident either way.
    Texture(usize),
    /// A view left without a host view (textures the title placed itself),
    /// by kind (diagnostics: `KINDS`).
    Left(#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))] usize),
}

/// Kinds of views left without a host view, for the census.
#[cfg(feature = "diagnostics")]
const KINDS: [&str; 4] = ["buffer", "unordered buffer", "placed texture", "other"];

/// A heap's slots that view title memory, and the distinct buffer ranges
/// and textures among them (with how many slots view each).
#[derive(Default)]
pub(crate) struct Viewed {
    inner: Mutex<Inner>,
    /// Held while a submission uploads the heap's textures ([`uploads`]):
    /// the title releasing a texture waits for it ([`forget`]), and its
    /// slots change meanwhile ([`Viewed::set`], under `inner` alone). Held
    /// before `inner`, never after.
    uploading: Mutex<()>,
}

type Range = (usize, u64, u64, bool);

/// A merged range: copy, start, bytes, unordered access.
type Hull = (Arc<Shadow>, u64, u64, bool);

#[derive(Default)]
struct Inner {
    slots: HashMap<u32, Seen>,
    ranges: BTreeMap<Range, (u32, Arc<Shadow>)>,
    textures: BTreeMap<usize, u32>,
    /// `ranges` merged per copy and kind ([`Viewed::ranges`]), while no
    /// range is added or dropped: every list running heap shaders asks.
    hulls: Option<Vec<Hull>>,
    /// Per copy and kind (unordered access): the copy, and how many ranges
    /// start and end at each offset, so that the hulls are made from the
    /// copies, not from every range (the title rewrites slots between most
    /// lists, and remerging the world's 130,000 ranges each time cost 0.15
    /// s per frame).
    ends: HashMap<(usize, bool), Ends>,
}

/// A copy, and the counts of its ranges' starts and ends.
type Ends = (Arc<Shadow>, BTreeMap<u64, u32>, BTreeMap<u64, u32>);

/// One more (`add`) or one fewer of `at` in `counts`.
fn tally(counts: &mut BTreeMap<u64, u32>, at: u64, add: bool) {
    let n = counts.entry(at).or_insert(0);
    *n = if add { *n + 1 } else { n.saturating_sub(1) };
    if *n == 0 {
        counts.remove(&at);
    }
}

impl Inner {
    fn count(&mut self, seen: &Seen, add: bool) {
        let step = |n: &mut u32| {
            if add {
                *n += 1
            } else {
                *n = n.saturating_sub(1)
            }
        };
        match seen {
            Seen::Buffer(shadow, address, len, uav) => {
                let key = (Arc::as_ptr(shadow) as usize, *address, address + len, *uav);
                let e = self
                    .ranges
                    .entry(key)
                    .or_insert_with(|| (0, shadow.clone()));
                let was = e.0;
                step(&mut e.0);
                let now = e.0;
                if now == 0 {
                    self.ranges.remove(&key);
                }
                // A range came or went: its copy's hull may change.
                if (was == 0) != (now == 0) {
                    self.hulls = None;
                    let ends = self
                        .ends
                        .entry((key.0, key.3))
                        .or_insert_with(|| (shadow.clone(), BTreeMap::new(), BTreeMap::new()));
                    tally(&mut ends.1, key.1, now > 0);
                    tally(&mut ends.2, key.2, now > 0);
                    if ends.1.is_empty() {
                        self.ends.remove(&(key.0, key.3));
                    }
                }
            }
            Seen::Texture(r) => {
                let n = self.textures.entry(*r).or_insert(0);
                step(n);
                if *n == 0 {
                    self.textures.remove(r);
                } else {
                    // Viewed now: the next submission looks at it once.
                    crate::texture::mark_ready(*r);
                }
            }
            Seen::Left(_) => {}
        }
    }
}

impl Viewed {
    /// Title slot `index` now holds `view` (none: no view), made on the
    /// host (`made`) or left without a host view.
    pub(crate) fn set(&self, index: u32, view: Option<&View>, made: bool) {
        let seen = view.and_then(|v| {
            if made {
                seen(v)
            } else {
                Some(Seen::Left(left_kind(v)))
            }
        });
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = inner.slots.remove(&index) {
            inner.count(&old, false);
        }
        if let Some(seen) = seen {
            inner.count(&seen, true);
            inner.slots.insert(index, seen);
        }
    }

    /// The title slots holding a title texture with a host texture, that
    /// texture, and what `probe` says of it, asked under the lock the title
    /// releasing a texture waits for ([`forget`]): it is alive then
    /// (`descriptor::host`'s memory probe).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn texture_slots<T: Copy>(
        &self,
        probe: impl Fn(usize) -> T,
    ) -> Vec<(u32, usize, T)> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut asked = std::collections::HashMap::new();
        inner
            .slots
            .iter()
            .filter_map(|(&i, s)| {
                if let Seen::Texture(r) = s {
                    Some((i, *r))
                } else {
                    None
                }
            })
            .map(|(i, r)| (i, r, *asked.entry(r).or_insert_with(|| probe(r))))
            .collect()
    }

    /// The title slots viewing a copy the runtime let go before remapping
    /// its memory (`crate::shadow::let_go`).
    pub(crate) fn let_go_slots(&self) -> Vec<u32> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .slots
            .iter()
            .filter(|(_, seen)| matches!(seen, Seen::Buffer(copy, ..) if copy.is_let_go()))
            .map(|(&index, _)| index)
            .collect()
    }

    /// The title ranges its unordered views reach, merged per copy: where
    /// shaders writing through the heap's views may write.
    pub(crate) fn unordered(&self) -> Vec<(usize, usize)> {
        self.ranges()
            .into_iter()
            .filter(|h| h.3)
            .map(|(_, from, len, _)| (from as usize, (from + len) as usize))
            .collect()
    }

    /// The buffer ranges views reach, merged per host copy and kind
    /// (shader resource, unordered access): copy, start, bytes.
    fn ranges(&self) -> Vec<Hull> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(hulls) = &inner.hulls {
            return hulls.clone();
        }
        // Diagnostics: the slots walked again since a view changed.
        #[cfg(feature = "diagnostics")]
        let _walk = crate::watch::Timed::new(crate::copystat::C::HeapWalkUs);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::HeapWalks, 1);
        let hulls: Vec<Hull> = inner
            .ends
            .iter()
            .filter_map(|(&(_, uav), (shadow, starts, ends))| {
                let (&from, &to) = (starts.keys().next()?, ends.keys().next_back()?);
                Some((shadow.clone(), from, to - from, uav))
            })
            .collect();
        inner.hulls = Some(hulls.clone());
        hulls
    }
}

/// What a made view reads that title memory feeds.
fn seen(view: &View) -> Option<Seen> {
    let placed = crate::descriptor::host::placed_texture(view);
    let view = placed.as_ref().unwrap_or(view);
    // Every host texture: kept resident while viewed ([`uploads`]), the
    // ones the host GPU writes too.
    if let View::Shader(resource, _) = view
        && crate::resource::host_resource(*resource as This).is_some()
    {
        return Some(Seen::Texture(*resource));
    }
    // The copy the host view reads.
    let (shadow, address, len) = match *view {
        View::Constant(address, size) => {
            let len = u64::from(size);
            (
                (len > 0)
                    .then(|| crate::shadow::find(address, len))
                    .flatten()?,
                address,
                len,
            )
        }
        _ => crate::descriptor::host::view_copy(view)?,
    };
    let uav = matches!(view, View::Unordered(..) | View::Placed(true, ..));
    if len == 0 {
        return None;
    }
    let len = len.min(shadow.left(address));
    Some(Seen::Buffer(shadow, address, len, uav))
}

fn left_kind(view: &View) -> usize {
    match view {
        View::Placed(_, resource, _) if resource[0] != 1 => 2,
        View::Unordered(..) | View::Placed(true, ..) => 1,
        View::Shader(..) | View::Placed(false, ..) | View::Constant(..) => 0,
        _ => 3,
    }
}

/// At submission, before anything else of it: the textures the heaps of its
/// heap-indexing lists view are brought up to date, those whose title
/// memory changed copied into their host textures by a list of ours, which
/// the submission runs first (and leaves them readable by shaders).
///
/// shortcut: a title copy into texture memory recorded in the same
/// submission shows from the next one on.
pub(crate) fn uploads(heaps: &[Arc<Viewed>]) -> Option<Uploads> {
    const SHADER_RESOURCE: u32 = 0x40 | 0x80;
    let taken = UPLOAD_LIST.lock().unwrap_or_else(|e| e.into_inner()).pop();
    let holder = match taken {
        // Closed by the last submission, which has run.
        Some(holder) => {
            holder.0.reset();
            holder
        }
        // Made open.
        None => Holder(Box::new(crate::host::host()?.new_list().ok()?)),
    };
    let list = &*holder.0;
    #[cfg(feature = "diagnostics")]
    crate::host::stamp_upload_start(&list.list);
    let mut recorded = false;
    let mut done = std::collections::HashSet::new();
    let spread = spread_uploads();
    // With the copy queue on, the CPU way's copies go to it (`crate::copyqueue`).
    let mut copies = crate::host::host().and_then(|h| crate::copyqueue::Copies::take(&h.device));
    // And the GPU way's detiling, on a compute queue of ours: built when
    // loaded, the submission only records it.
    let mut detiles = crate::host::host().and_then(|h| crate::copyqueue::Copies::take_compute(&h.device));
    // The CPU way's textures go apart when spread or when they may go to
    // the copy queue.
    let apart = spread || copies.is_some();
    // Spread: the CPU way's textures, refreshed together once all are
    // known, then recorded; their heaps' uploads stay held until then.
    let mut held = Vec::new();
    let mut cpu: Vec<(This, windows::Win32::Graphics::Direct3D12::ID3D12Resource)> = Vec::new();
    let mut stagings: Vec<Arc<crate::texture::Staging>> = Vec::new();
    // And the GPU way's copies of title memory, done together after.
    let deferred = spread.then(crate::texture::Deferred::new);
    // Each heap once: a heap two lists of the submission bind comes twice,
    // and apart its lock is still held when the second asks for it (the
    // submitting thread waited on itself, the title's threads on it).
    let mut heaps: Vec<&Arc<Viewed>> = heaps.iter().collect();
    heaps.sort_unstable_by_key(|v| Arc::as_ptr(v));
    heaps.dedup_by(|a, b| Arc::ptr_eq(a, b));
    // The ready list: only the textures an event named, or that nothing
    // tells the changes of, are looked at (`VICTORY_OFF=ready` looks at
    // every texture the heaps view, as before).
    let listed = crate::switch::kept("ready");
    let mut wanted = if listed {
        crate::texture::ready_now()
    } else {
        Default::default()
    };
    let mut looked: Vec<usize> = Vec::new();
    for viewed in heaps {
        // Held while uploading: the title releasing a texture (and its
        // memory) waits in `forget`. The slots are not: the title's threads
        // binding views change them meanwhile, and a texture viewed after
        // the look below waits for the next submission, as one viewed
        // after the lists were recorded does.
        let uploading = viewed.uploading.lock().unwrap_or_else(|e| e.into_inner());
        let looking: Vec<usize> = {
            let inner = viewed.inner.lock().unwrap_or_else(|e| e.into_inner());
            if listed {
                wanted
                    .iter()
                    .copied()
                    .filter(|r| inner.textures.contains_key(r))
                    .collect()
            } else {
                inner.textures.keys().copied().collect()
            }
        };
        for r in looking {
            if !done.insert(r) {
                continue;
            }
            wanted.remove(&r);
            // Off the list before the look: a change after it lists it again.
            crate::texture::unready(r);
            // False for what takes no title memory: never looked at again.
            let mut again = true;
            'look: {
                // Asking for it stamps it used and makes it resident again if
                // eviction took it: a shader may pick it by index in this
                // submission, and no list tracks it (`crate::resource`).
                let reaching = std::time::Instant::now();
                let reached = crate::resource::host_resource(r as This);
                SPLIT[0].fetch_add(1, Relaxed);
                SPLIT[1].fetch_add(reaching.elapsed().as_micros() as u64, Relaxed);
                let Some(texture) = reached else {
                    again = false;
                    break 'look;
                };
                if !crate::texture::title_written(texture) {
                    again = false;
                    break 'look;
                }
                if apart {
                    match crate::texture::upload_way(r as This, texture) {
                        crate::texture::UploadWay::Nothing => break 'look,
                        crate::texture::UploadWay::Cpu(staging) => {
                            cpu.push((r as This, texture.clone()));
                            stagings.push(staging);
                            break 'look;
                        }
                        crate::texture::UploadWay::Gpu => {}
                    }
                }
                let uploading = std::time::Instant::now();
                #[cfg(feature = "diagnostics")]
                crate::host::stamp_upload(&list.list, crate::host::UploadPart::Other);
                let changed =
                    crate::texture::upload_changed(list, detiles.as_mut(), r as This, texture);
                #[cfg(feature = "diagnostics")]
                crate::host::stamp_upload(&list.list, crate::host::UploadPart::Work);
                SPLIT[2].fetch_add(uploading.elapsed().as_micros() as u64, Relaxed);
                if changed {
                    crate::list::ensure_state(list, r as This, SHADER_RESOURCE);
                    #[cfg(feature = "diagnostics")]
                    crate::host::stamp_upload(&list.list, crate::host::UploadPart::Readable);
                    recorded = true;
                    #[cfg(feature = "diagnostics")]
                    UPLOADED.fetch_add(1, Relaxed);
                }
            }
            // Asked while the heap is held: the title releasing a texture
            // waits in `forget`. Apart, once the refreshes are done.
            if listed && again {
                if apart {
                    looked.push(r);
                } else if crate::texture::needs_look(r as This) {
                    crate::texture::keep_ready(r);
                }
            }
        }
        if apart {
            held.push(uploading);
        }
    }
    if !stagings.is_empty() {
        let refreshed: Vec<std::sync::atomic::AtomicBool> = stagings
            .iter()
            .map(|_| std::sync::atomic::AtomicBool::new(false))
            .collect();
        if spread {
            crate::pool::for_each(stagings.len(), &|k| {
                refreshed[k].store(stagings[k].refresh(), Relaxed)
            });
        } else {
            for (staging, refreshed) in stagings.iter().zip(&refreshed) {
                refreshed.store(staging.refresh(), Relaxed);
            }
        }
        for (((r, texture), staging), refreshed) in cpu.iter().zip(&stagings).zip(&refreshed) {
            if refreshed.load(Relaxed) {
                #[cfg(test)]
                tests::SPREAD_RECORDED.set(tests::SPREAD_RECORDED.get() + 1);
                #[cfg(feature = "diagnostics")]
                crate::host::stamp_upload(&list.list, crate::host::UploadPart::Other);
                let queued = copies
                    .as_mut()
                    .is_some_and(|c| crate::texture::record_copy(c, list, *r, texture, staging));
                if !queued {
                    crate::texture::record_upload(list, *r, texture, staging);
                }
                #[cfg(feature = "diagnostics")]
                crate::host::stamp_upload(&list.list, crate::host::UploadPart::Work);
                crate::list::ensure_state(list, *r, SHADER_RESOURCE);
                #[cfg(feature = "diagnostics")]
                crate::host::stamp_upload(&list.list, crate::host::UploadPart::Readable);
                recorded = true;
                #[cfg(feature = "diagnostics")]
                UPLOADED.fetch_add(1, Relaxed);
            }
        }
    }
    if listed {
        // Looked at while the heaps were held, apart: a change left, or no
        // event to tell of one, and the next submission looks again.
        for r in looked {
            if crate::texture::needs_look(r as This) {
                crate::texture::keep_ready(r);
            }
        }
    }
    if let Some(deferred) = deferred {
        let _copies = deferred.run();
        #[cfg(test)]
        tests::SPREAD_RECORDED.set(tests::SPREAD_RECORDED.get() + _copies);
    }
    drop(held);
    #[cfg(feature = "diagnostics")]
    crate::host::stamp_upload(&list.list, crate::host::UploadPart::Other);
    list.close();
    // Dropped (given back) if it has nothing to copy.
    let copies = copies.filter(|c| c.count() > 0).filter(|_| recorded);
    let copies = copies.and_then(|mut c| c.close().then_some(c));
    let detiles = detiles.filter(|c| c.count() > 0).filter(|_| recorded);
    let detiles = detiles.and_then(|mut c| c.close().then_some(c));
    if recorded {
        return Some(Uploads(Some(holder), copies, detiles));
    }
    // A list recording nothing is not run (its reset next time is fine).
    give_back(holder);
    None
}

/// `VICTORY_SPREAD_UPLOADS=1`: [`uploads`] detiles the CPU way's changed
/// textures together on [`crate::pool`], then records their copies, instead
/// of one after another. Off by default until a run shows it safe.
fn spread_uploads() -> bool {
    #[cfg(test)]
    if tests::SPREAD.get() {
        return true;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_SPREAD_UPLOADS").is_ok_and(|v| v == "1"))
}

/// Upload lists between submissions. A submission takes one out and its
/// completion puts it back: one prepared while another runs
/// (`crate::overlap`) takes another. Owned rather than held under a lock
/// guard, so a completion on another thread can give it back
/// (`VICTORY_ASYNC`).
static UPLOAD_LIST: Mutex<Vec<Holder>> = Mutex::new(Vec::new());

/// Upload lists kept between submissions, at most.
const UPLOAD_LISTS: usize = 2;

/// Gives an upload list back for a later submission.
fn give_back(holder: Holder) {
    let mut free = UPLOAD_LIST.lock().unwrap_or_else(|e| e.into_inner());
    if free.len() < UPLOAD_LISTS {
        free.push(holder);
    }
}

/// The upload list, boxed: a submission names its lists by address until
/// it has run, and the holder moves.
pub(crate) struct Holder(Box<HostList>);
// SAFETY: D3D12 objects are free-threaded; the list is used by one
// submission at a time.
unsafe impl Send for Holder {}

/// The upload list of a submission, ours until it has run.
pub(crate) struct Uploads(
    Option<Holder>,
    Option<crate::copyqueue::Copies>,
    Option<crate::copyqueue::Copies>,
);

impl Uploads {
    pub(crate) fn list(&self) -> &HostList {
        &self.0.as_ref().expect("given back only when dropped").0
    }

    /// Its copies for the copy queue, run before the upload list (`crate::copyqueue`).
    pub(crate) fn copies(&self) -> Option<&crate::copyqueue::Copies> {
        self.1.as_ref()
    }

    /// Its detiling for the compute queue, run after the copies.
    pub(crate) fn detiles(&self) -> Option<&crate::copyqueue::Copies> {
        self.2.as_ref()
    }
}

/// The submission has run: the list goes back for the next.
impl Drop for Uploads {
    fn drop(&mut self) {
        if let Some(holder) = self.0.take() {
            give_back(holder);
        }
    }
}

/// Per submission: brings the buffer ranges a heap's views reach up to date
/// (in the submission's batch of refreshes): the pages the title changed
/// since their copies took them.
///
/// shortcut: what shaders write through the heap's unordered access views
/// stays in the host copies (later draws read it there) and does not go
/// back to title memory, so the CPU does not see it, and a page the title
/// also writes is copied over from title memory, losing the GPU's bytes
/// there. Copying back the whole unordered ranges after every submission
/// (about 1 GB of them in the world) cost seconds per frame; the upgrade
/// is shaders marking the pages they write (as `crate::memory` does).
pub(crate) fn refresh(viewed: &Viewed, mut add: impl FnMut(&Arc<Shadow>, usize, usize)) {
    for (shadow, address, len, _) in viewed.ranges() {
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::HeapRanges, 1);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::HeapRangeBytes, len);
        add(&shadow, address as usize, len as usize);
    }
}

/// Of [`uploads`]: textures looked at, microseconds reaching them
/// (`resource::host_resource`: residency, levels backed, made if not yet)
/// and uploading them where their memory changed.
static SPLIT: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];

/// [`SPLIT`] since the last call: textures, ms reaching, ms uploading.
pub(crate) fn take_split() -> (u64, f64, f64) {
    let [n, reach, upload] = [0, 1, 2].map(|i| SPLIT[i].swap(0, Relaxed));
    (n, reach as f64 / 1e3, upload as f64 / 1e3)
}

/// Draws and dispatches run with heap-indexing shaders, those of them
/// writing through the heap, textures uploaded for heaps (diagnostics).
static HEAP_DRAWS: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
#[cfg(feature = "diagnostics")]
static UPLOADED: AtomicU64 = AtomicU64::new(0);

/// A draw or dispatch runs a shader that indexes the heap (and writes
/// through it).
pub(crate) fn note_draw(writes: bool) {
    HEAP_DRAWS[0].fetch_add(1, Relaxed);
    if writes {
        HEAP_DRAWS[1].fetch_add(1, Relaxed);
    }
}

/// Every view heap's registry.
static HEAPS: Mutex<Vec<std::sync::Weak<Viewed>>> = Mutex::new(Vec::new());

pub(crate) fn register(viewed: &Arc<Viewed>) {
    let mut heaps = HEAPS.lock().unwrap_or_else(|e| e.into_inner());
    heaps.retain(|h| h.strong_count() > 0);
    heaps.push(Arc::downgrade(viewed));
}

/// The title released `resource`: slots viewing it as a texture view
/// nothing to upload any more (its memory may be gone).
pub(crate) fn forget(resource: usize) {
    let heaps = HEAPS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for viewed in heaps.iter().filter_map(std::sync::Weak::upgrade) {
        let _uploaded = viewed.uploading.lock().unwrap_or_else(|e| e.into_inner());
        let mut inner = viewed.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.textures.remove(&resource).is_some() {
            inner
                .slots
                .retain(|_, seen| !matches!(seen, Seen::Texture(r) if *r == resource));
        }
    }
}

/// Logs, per frame over `frames`, the heap-indexed draws, and what the
/// view heaps' slots view (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn log(frames: f64) {
    let [draws, writes] = [0, 1].map(|i| HEAP_DRAWS[i].swap(0, Relaxed) as f64 / frames);
    let uploaded = UPLOADED.swap(0, Relaxed) as f64 / frames;
    let heaps = HEAPS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for viewed in heaps.iter().filter_map(std::sync::Weak::upgrade) {
        let inner = viewed.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut left = [0u32; KINDS.len()];
        let (mut buffers, mut textures) = (0u32, 0u32);
        for seen in inner.slots.values() {
            match seen {
                Seen::Buffer(..) => buffers += 1,
                Seen::Texture(_) => textures += 1,
                Seen::Left(k) => left[*k] += 1,
            }
        }
        let bytes: u64 = inner.ranges.keys().map(|&(_, a, b, _)| b - a).sum();
        drop(inner);
        let hulls = viewed.ranges();
        let uav_hulls: u64 = hulls.iter().filter(|r| r.3).map(|r| r.2).sum();
        let all_hulls: u64 = hulls.iter().map(|r| r.2).sum();
        let inner = viewed.inner.lock().unwrap_or_else(|e| e.into_inner());
        let copies = {
            let mut c: Vec<usize> = inner.ranges.keys().map(|k| k.0).collect();
            c.dedup();
            c.len()
        };
        let left: Vec<String> = KINDS
            .iter()
            .zip(left)
            .map(|(k, n)| format!("{k} {n}"))
            .collect();
        let all = crate::shadow::all();
        let all_bytes: u64 = all.iter().map(|s| s.range().1).sum();
        tracing::info!(
            "heap views: {draws:.0} draws/frame index the heap ({writes:.0} writing through it), \
             {uploaded:.0} textures uploaded/frame; slots: {buffers} buffer views ({} ranges, \
             {:.1} MB, {copies} copies), {textures} textures ({} distinct); \
             left null: {}; host copies of title memory: {} ({:.1} MB); hulls {:.1} MB, unordered {:.1} MB",
            inner.ranges.len(),
            bytes as f64 / 1e6,
            inner.textures.len(),
            left.join(", "),
            all.len(),
            all_bytes as f64 / 1e6,
            all_hulls as f64 / 1e6,
            uav_hulls as f64 / 1e6
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{HRESULT, S_OK};
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::core::s;

    thread_local! {
        /// `VICTORY_SPREAD_UPLOADS` on for submissions on this thread.
        pub(super) static SPREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// Uploads recorded after a spread refresh, and copies done
        /// together, on this thread.
        pub(super) static SPREAD_RECORDED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// The heap's textures read the same with their uploads spread.
    #[test]
    fn heap_textures_are_current_with_uploads_spread() {
        SPREAD.set(true);
        heap_views_are_current();
        placed_textures_picked_by_index_are_read();
        SPREAD.set(false);
        if crate::host::host().is_some() {
            assert!(SPREAD_RECORDED.get() > 0, "uploads went the spread way");
        }
    }

    /// A heap two lists of one submission bind is named twice: with the
    /// uploads apart (spread or on the copy queue), each heap's lock is
    /// held to the end, so the second time must not ask for it again.
    #[test]
    fn a_heap_named_twice_is_uploaded_once() {
        if crate::host::host().is_none() {
            println!("skipped: no host GPU");
            return;
        }
        let viewed = Arc::new(Viewed::default());
        let (sent, got) = std::sync::mpsc::channel();
        let heaps = vec![viewed.clone(), viewed.clone()];
        std::thread::spawn(move || {
            SPREAD.set(true);
            drop(uploads(&heaps));
            SPREAD.set(false);
            let _ = sent.send(());
        });
        // A deadlock never sends; a slow host still does well within this.
        assert!(
            got.recv_timeout(std::time::Duration::from_secs(60)).is_ok(),
            "uploads waited on a lock it held"
        );
        assert!(viewed.inner.try_lock().is_ok(), "the heap's lock is let go");
        assert!(viewed.uploading.try_lock().is_ok(), "the heap's upload lock is let go");
    }

    /// While a submission uploads a heap's textures, the title's threads
    /// still change its slots (binding views must not wait for uploads),
    /// and the title releasing a texture waits until the uploads end.
    #[test]
    fn slots_change_while_uploads_hold_the_heap() {
        let viewed = Arc::new(Viewed::default());
        register(&viewed);
        let uploading = viewed.uploading.lock().unwrap();
        let (set, was_set) = std::sync::mpsc::channel();
        let v = viewed.clone();
        std::thread::spawn(move || {
            v.set(7, None, false);
            let _ = set.send(());
        });
        assert!(
            was_set.recv_timeout(std::time::Duration::from_secs(60)).is_ok(),
            "a slot changed while the uploads held the heap"
        );
        let (gone, was_gone) = std::sync::mpsc::channel();
        let (started, has_started) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = started.send(());
            forget(0x7e57_0000);
            let _ = gone.send(());
        });
        has_started.recv().unwrap();
        assert!(was_gone.try_recv().is_err(), "forget waits for the uploads");
        drop(uploading);
        assert!(
            was_gone.recv_timeout(std::time::Duration::from_secs(60)).is_ok(),
            "forget ends once the uploads let the heap go"
        );
    }

    /// The heap's textures read the same when the CPU way's copies run on
    /// the copy queue, spread or not.
    #[test]
    fn heap_textures_are_current_with_copies_on_the_copy_queue() {
        crate::texture::CPU_WAY.set(true);
        crate::copyqueue::tests::ON.set(true);
        heap_views_are_current();
        placed_textures_picked_by_index_are_read();
        SPREAD.set(true);
        heap_views_are_current();
        SPREAD.set(false);
        crate::copyqueue::tests::ON.set(false);
        crate::texture::CPU_WAY.set(false);
        if crate::host::host().is_some() {
            assert!(
                crate::copyqueue::tests::RAN.get() > 0,
                "copies ran on the copy queue"
            );
        }
    }

    /// The heap's textures read the same when the GPU way's detiling runs
    /// on the compute queue (the default), and it ran there.
    #[test]
    fn heap_textures_are_current_with_detiling_on_the_compute_queue() {
        crate::copyqueue::tests::RAN.set(0);
        heap_views_are_current();
        placed_textures_picked_by_index_are_read();
        if crate::host::host().is_some() && crate::copyqueue::compute_on() {
            assert!(
                crate::copyqueue::tests::RAN.get() > 0,
                "detiling ran on the compute queue"
            );
        }
    }

    /// Reads slots 0 (raw buffer) and 2 (texture) of the heap and writes
    /// slot 1 (raw unordered buffer): through a table over the heap's
    /// start, the same slots a shader indexing the heap reads.
    const SOURCE: &str = r#"
#define RS "DescriptorTable(SRV(t0), UAV(u0), SRV(t1))"
ByteAddressBuffer src : register(t0);
RWByteAddressBuffer dst : register(u0);
Texture2D<float4> tex : register(t1);
[RootSignature(RS)]
[numthreads(16, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint texel = (uint)round(tex.Load(int3(id.x % 4, 0, 0)).x * 255.0);
    dst.Store(id.x * 4, src.Load(id.x * 4) + texel);
}
"#;

    fn compile() -> (ID3D12RootSignature, ID3D12PipelineState) {
        let host = crate::host::host().unwrap();
        let (mut code, mut errors): (Option<ID3DBlob>, Option<ID3DBlob>) = (None, None);
        // SAFETY: the source and names outlive the call.
        unsafe {
            D3DCompile(
                SOURCE.as_ptr().cast(),
                SOURCE.len(),
                s!("heap"),
                None,
                None,
                s!("main"),
                s!("cs_5_1"),
                0,
                0,
                &mut code,
                Some(&mut errors),
            )
            .unwrap();
        }
        let code = code.unwrap();
        // SAFETY: the blob's own bytes.
        let bytes = unsafe {
            std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize())
        };
        // SAFETY: a compiled shader with its root signature inside.
        unsafe {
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

    /// A title resource from a description in the console's layout (56
    /// bytes: dimension, alignment, width, height, depth and mips, format,
    /// samples, layout, flags).
    fn resource(dimension: u32, width: u64, height: u32, format: u32, layout: u32) -> This {
        let desc: [u32; 14] = [
            dimension,
            0,
            0,
            0,
            width as u32,
            (width >> 32) as u32,
            height,
            1 | 1 << 16,
            format,
            1,
            0,
            layout,
            0,
            0,
        ];
        let properties = [1u32, 0, 0, 0, 0];
        let mut out = std::ptr::null();
        let iid = crate::object::guid(
            0x696442be,
            0xa72e,
            0x4059,
            [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
        );
        let made: HRESULT = crate::resource::create_committed(
            std::ptr::null(),
            properties.as_ptr().cast(),
            0,
            desc.as_ptr().cast(),
            0,
            std::ptr::null(),
            &iid,
            &mut out,
        );
        assert_eq!(made, S_OK);
        out
    }

    /// A title resource at `address` (title memory of its own), as the
    /// title places buffers and textures in its heaps.
    fn resource_at(
        address: usize,
        dimension: u32,
        width: u64,
        height: u32,
        format: u32,
        layout: u32,
    ) -> This {
        let desc: [u32; 14] = [
            dimension,
            0,
            0,
            0,
            width as u32,
            (width >> 32) as u32,
            height,
            1 | 1 << 16,
            format,
            1,
            0,
            layout,
            0,
            0,
        ];
        let mut out = std::ptr::null();
        let iid = crate::object::guid(
            0x696442be,
            0xa72e,
            0x4059,
            [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
        );
        let made = crate::resource::create_at_address(
            std::ptr::null(),
            address as u64,
            desc.as_ptr().cast(),
            0,
            std::ptr::null(),
            &iid,
            &mut out,
        );
        assert_eq!(made, S_OK);
        out
    }

    const LINEAR: u32 = 0x100;

    /// A copy's hull is its live ranges' first start to last end, kept as
    /// slots come and go; a copy no slot views any more has none.
    #[test]
    fn hulls_follow_the_ranges() {
        let memory = vec![0u8; 0x1000];
        let at = memory.as_ptr() as u64;
        crate::shadow::register(at as usize, at, 0x1000);
        let Some(copy) = crate::shadow::find(at, 0x1000) else {
            crate::shadow::unregister(at as usize, at);
            return; // no host GPU here
        };
        let viewed = Viewed::default();
        let set = |slot: u32, range: Option<(u64, u64)>| {
            let mut inner = viewed.inner.lock().unwrap();
            if let Some(old) = inner.slots.remove(&slot) {
                inner.count(&old, false);
            }
            if let Some((from, len)) = range {
                let seen = Seen::Buffer(copy.clone(), at + from, len, false);
                inner.count(&seen, true);
                inner.slots.insert(slot, seen);
            }
        };
        let hull = || {
            viewed
                .ranges()
                .iter()
                .map(|h| (h.1 - at, h.2))
                .collect::<Vec<_>>()
        };
        set(0, Some((0x100, 0x100)));
        set(1, Some((0x800, 0x200)));
        set(2, Some((0x100, 0x100)));
        assert_eq!(hull(), [(0x100, 0x900)]);
        set(1, None);
        assert_eq!(hull(), [(0x100, 0x100)], "the far range gone");
        set(0, None);
        assert_eq!(hull(), [(0x100, 0x100)], "one slot still views it");
        set(2, None);
        assert!(hull().is_empty());
        crate::shadow::unregister(at as usize, at);
    }

    /// The title writes a buffer and a texture, and views of them and of an
    /// output buffer into its heap; a shader reaching them only through the
    /// heap (no table entry names them) reads what the title wrote at
    /// submission, every round (the title rewrites both each time, as Bink
    /// rewrites its planes every frame). The output buffer is not read back
    /// into title memory (`refresh`'s shortcut): it is read from its host
    /// copy.
    #[test]
    fn heap_views_are_current() {
        let _tables = crate::memory::tests::tables();
        let (src, dst) = (resource(1, 256, 1, 0, 1), output());
        let tex = resource(3, 4, 1, 28, LINEAR);
        let write = |base: u32, texel: u8| {
            let (src_bytes, _) = crate::resource::buffer_bytes(src).unwrap();
            let (tex_bytes, tex_desc) = crate::resource::texture_memory(tex).unwrap();
            let size = crate::resource::texture_layout(&tex_desc).unwrap().planes[0]
                .layout
                .size as usize;
            // SAFETY: the resources' own memory, 256 bytes and the texture's.
            unsafe {
                let words = std::slice::from_raw_parts_mut(src_bytes.cast::<u32>(), 64);
                for (i, w) in words.iter_mut().enumerate() {
                    *w = base + i as u32;
                }
                std::ptr::write_bytes(tex_bytes.cast_mut(), texel, size);
            }
        };
        rounds(src, dst, |at| own_view(tex, at), write);
    }

    /// Title textures of one memory share a host texture and its upload
    /// state, made for whichever asked first. A heap viewing another of
    /// them reads every change, though the first is in no heap (one the
    /// title binds only in tables, or released).
    #[test]
    fn heap_views_of_a_texture_sharing_its_host_copy_are_current() {
        let Some(host) = crate::host::host() else {
            println!("skipped: no host GPU");
            return;
        };
        let (a, _) = crate::watch::tests::twin_views(2);
        let src = resource_at(a, 1, 256, 1, 0, 1);
        let first = resource_at(a + PAGE_BYTES, 3, 4, 1, 28, LINEAR);
        let second = resource_at(a + PAGE_BYTES, 3, 4, 1, 28, LINEAR);
        let copy = |r| crate::resource::host_copy(r).expect("a host copy");
        assert!(Arc::ptr_eq(&copy(first), &copy(second)), "one host texture");
        // The first makes the upload state, outside any heap.
        let list = host.new_list().unwrap();
        let texture = crate::resource::host_resource(first).expect("a host texture");
        assert!(crate::texture::upload_changed(&list, None, first, texture));
        crate::list::ensure_state(&list, first, 0x40 | 0x80);
        list.close();
        host.execute(&[&list]);
        let (_, tex_desc) = crate::resource::texture_memory(second).unwrap();
        let size = crate::resource::texture_layout(&tex_desc).unwrap().planes[0]
            .layout
            .size as usize;
        let write = |base: u32, texel: u8| {
            // SAFETY: the buffer's and the texture's pages of the view.
            unsafe {
                let words = std::slice::from_raw_parts_mut(a as *mut u32, 64);
                for (i, w) in words.iter_mut().enumerate() {
                    *w = base + i as u32;
                }
                std::ptr::write_bytes((a + PAGE_BYTES) as *mut u8, texel, size);
            }
        };
        rounds(src, output(), |at| own_view(second, at), write);
    }

    /// The same with the texture viewed as memory the title placed itself
    /// (`create_placed_srv`), which no table reads: its slot waits in the
    /// heap's texture queue until `serve_textures` makes it, then reads the
    /// texels, not the null view's zeros.
    #[test]
    fn placed_textures_picked_by_index_are_read() {
        let _tables = crate::memory::tests::tables();
        let (src, dst) = (resource(1, 256, 1, 0, 1), output());
        let tex = resource(3, 4, 1, 28, LINEAR);
        placed_rounds(src, dst, tex);
    }

    /// [`rounds`] with `tex` viewed as memory the title placed itself.
    fn placed_rounds(src: This, dst: This, tex: This) {
        let (tex_bytes, tex_desc) = crate::resource::texture_memory(tex).unwrap();
        let size = crate::resource::texture_layout(&tex_desc).unwrap().planes[0]
            .layout
            .size as usize;
        let address = tex_bytes as u64;
        let placed = move |at: u64| {
            let resource: [u32; 14] = [3, 0, 0, 0, 4, 0, 1, 1 | 1 << 16, 28, 1, 0, LINEAR, 0, 0];
            // Format, 2D, the default mapping, then the most detailed level
            // and the level count; the memory address after the plain view.
            let mut desc = [0u32; 16];
            desc[..6].copy_from_slice(&[28, 4, 0x1688, 0, 0, 1]);
            (desc[10], desc[11]) = (address as u32, (address >> 32) as u32);
            crate::descriptor::create_placed_srv(std::ptr::null(), &resource, &desc, at);
        };
        let write = |base: u32, texel: u8| {
            let (src_bytes, _) = crate::resource::buffer_bytes(src).unwrap();
            // SAFETY: the resources' own memory, 256 bytes and the texture's.
            unsafe {
                let words = std::slice::from_raw_parts_mut(src_bytes.cast::<u32>(), 64);
                for (i, w) in words.iter_mut().enumerate() {
                    *w = base + i as u32;
                }
                std::ptr::write_bytes(tex_bytes.cast_mut(), texel, size);
            }
        };
        rounds(src, dst, placed, write);
    }

    /// The same with the texture made by the texture makers and made
    /// resident without waiting (`crate::resource::made_or_later`): its slot
    /// is written on a later serve, and reads the texels then.
    #[test]
    fn placed_textures_made_and_resident_later_are_read() {
        let _tables = crate::memory::tests::tables();
        crate::resource::TEXTURES_ASYNC.set(true);
        let (src, dst) = (resource(1, 256, 1, 0, 1), output());
        let tex = resource(3, 4, 1, 28, LINEAR);
        placed_rounds(src, dst, tex);
        crate::resource::TEXTURES_ASYNC.set(false);
    }

    /// A shader view of `tex` itself at heap slot `at`.
    fn own_view(tex: This, at: u64) {
        crate::descriptor::create_srv(std::ptr::null(), tex, std::ptr::null(), at);
    }

    /// The same with the buffer and the texture in one view of physical
    /// pages and the title writing them through another (the title fills its
    /// heaps through a pool view): every round must reach the shader.
    #[test]
    fn heap_views_follow_writes_through_another_mapping() {
        let _tables = crate::memory::tests::tables();
        let (a, b) = crate::watch::tests::twin_views(2);
        let src = resource_at(a, 1, 256, 1, 0, 1);
        let tex = resource_at(a + PAGE_BYTES, 3, 4, 1, 28, LINEAR);
        let dst = output();
        let (_, tex_desc) = crate::resource::texture_memory(tex).unwrap();
        let size = crate::resource::texture_layout(&tex_desc).unwrap().planes[0]
            .layout
            .size as usize;
        let write = |base: u32, texel: u8| {
            // SAFETY: the second view of the buffer's and the texture's pages.
            unsafe {
                let words = std::slice::from_raw_parts_mut(b as *mut u32, 64);
                for (i, w) in words.iter_mut().enumerate() {
                    *w = base + i as u32;
                }
                std::ptr::write_bytes((b + PAGE_BYTES) as *mut u8, texel, size);
            }
        };
        rounds(src, dst, |at| own_view(tex, at), write);
    }

    const PAGE_BYTES: usize = crate::watch::PAGE;

    /// The output buffer, 256 bytes in write-watched memory (as the title's
    /// pools), leaked: the submission's heap refresh takes it before the
    /// dispatch, so a later refresh (another test's submission, at random)
    /// finds the title's bytes unchanged and leaves what the shader wrote in
    /// the copy. A copy of untracked memory (the C heap, a committed
    /// resource's in tests) is copied whole each time, over the shader's
    /// bytes.
    fn output() -> This {
        resource_at(crate::watch::tests::pool(1), 1, 256, 1, 0, 1)
    }

    /// Three rounds of: record a dispatch reading slots 0 and 2 and writing
    /// slot 1 (`dst`, made by [`output`]), let the title `write` (after
    /// recording, before submitting), submit, check the output's host copy
    /// (which no refresh may copy over). `texture` writes the view of a
    /// texture at the slot handle it is given (slot 2).
    fn rounds(src: This, dst: This, texture: impl Fn(u64), write: impl Fn(u32, u8)) {
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let null = std::ptr::null();
        // A shader-visible view heap of 8 slots, in memory of its own.
        let heap_desc: [u32; 8] = [0, 8, 1, 0, 0, 0, 0, 0];
        let mut heap = null;
        let iid = crate::object::guid(
            0x8efb471d,
            0x616c,
            0x4f49,
            [0x90, 0xf7, 0x12, 0x7b, 0xb7, 0x63, 0xfa, 0x51],
        );
        assert_eq!(
            crate::descriptor::create_heap(null, heap_desc.as_ptr().cast(), &iid, &mut heap),
            S_OK
        );
        let title_heap = crate::descriptor::heap(heap);
        let slot = |i: u64| title_heap.start + 32 * i;
        // Raw views of 64 dwords: format R32_TYPELESS, buffer dimension,
        // the default mapping, then first element, count, stride, flags.
        let srv: [u32; 10] = [39, 1, 0x1688, 0, 0, 0, 64, 0, 1, 0];
        let uav: [u32; 10] = [39, 1, 0, 0, 64, 0, 0, 0, 1, 0];
        crate::descriptor::create_srv(null, src, &srv, slot(0));
        crate::descriptor::create_uav(null, dst, null, &uav, slot(1));
        texture(slot(2));
        let heap_host = title_heap.host().expect("a host view heap");
        // Made the first round, before any mark could name it.
        heap_host.without_read_marks();
        let (root, pso) = compile();
        let list = host.new_list().unwrap();
        let (dst_bytes, _) = crate::resource::buffer_bytes(dst).unwrap();
        let out = crate::shadow::find(dst_bytes as u64, 256).expect("the output's host copy");
        for (round, (base, texel)) in [(1000u32, 0x40u8), (5000, 0x10), (9000, 0x22)]
            .into_iter()
            .enumerate()
        {
            if round > 0 {
                list.reset();
            }
            // SAFETY: an open list, live objects of ours.
            unsafe {
                list.list
                    .SetDescriptorHeaps(&[Some(heap_host.heap.clone())]);
                list.list.SetComputeRootSignature(&root);
                list.list.SetComputeRootDescriptorTable(0, heap_host.gpu(0));
                list.list.SetPipelineState(&pso);
                list.list.Dispatch(4, 1, 1);
            }
            // As a heap-indexing draw does (`crate::draw`), once a frame.
            let frame = crate::frame::current() + 1000 * round as u64;
            let made = heap_host.serve_textures(frame);
            if round == 0 && crate::resource::TEXTURES_ASYNC.get() {
                // Its texture made by the texture makers, then made resident:
                // the slot is written on a later frame, null until then.
                assert_eq!(made, 0, "the slot written before its texture was made");
                let started = std::time::Instant::now();
                let mut later = 1;
                while heap_host.serve_textures(frame + later) == 0 {
                    assert!(
                        started.elapsed() < std::time::Duration::from_secs(20),
                        "the slot never written"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    later += 1;
                }
            }
            list.defer_heap(&heap_host.viewed);
            list.close();
            // The title writes after recording, before submitting.
            write(base, texel);
            host.execute(&[&list]);
            assert!(
                !out.stale(dst_bytes as usize, 256),
                "round {round}: a refresh would copy over the output"
            );
            let words = out.read_host(dst_bytes as u64, 64);
            for (i, &v) in words.iter().enumerate() {
                assert_eq!(
                    v,
                    base + i as u32 + u32::from(texel),
                    "round {round}, dword {i}"
                );
            }
        }
    }
}
