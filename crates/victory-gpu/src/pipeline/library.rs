//! Compiled host pipelines kept on disk, and the title pipelines worth
//! starting early.
//!
//! 1. Every host pipeline goes into the host's pipeline library, named by
//!    a hash of all that its host description holds (the translated
//!    shaders' code, which changes when a translation does, our root
//!    signature, the graphics state). The library is saved under the cache
//!    folder; the host refuses a library of another adapter or driver, and
//!    an entry whose description differs, so neither is ever used.
//!    A save copies all of a library, and a run that never reaches its end
//!    (a killed one) keeps only what was saved during play, so the library
//!    is kept in layers: libraries saved once and never written again,
//!    oldest first, and the pipelines stored since the newest (in this run
//!    and earlier ones), where stores go. Only those are saved, a few
//!    megabytes in a run and so within seconds; once they reach `LAYER_AT`
//!    they are saved as a layer of their own. A pipeline is not copied from
//!    one library into another (the host stores only a pipeline made or
//!    loaded by its description), so a layer is never folded into another.
//! 2. The title pipelines a run drew or dispatched with (made in time or
//!    not) are listed by a key known when the title creates them (their
//!    shader containers and graphics state); the next run hands those to
//!    the workers at creation, during loading. A full list keeps the
//!    latest run's first.
//!
//! 3. The pre-build (`victory translate --cache --pipelines`) lists the
//!    title pipelines it has put in the library, by the same key, so a
//!    second pre-build skips them without translating or loading anything.
//!    The list holds only for the library bytes it was saved with and for
//!    what names the pipelines (the translator, this module and `host`).
//!
//! The library is free-threaded but for loads of one pipeline on several
//! threads (`ID3D12Device1::CreatePipelineLibrary`, "Thread Safety"), so
//! pipelines of different names load at the same time. A load is not always
//! quick: the library of an AMD driver, as seen, holds about 140 bytes per pipeline,
//! and what its own cache lacks is compiled inside the load, for seconds.
//! Loaded one at a time, 650 pipelines kept the eight workers to one core
//! for minutes, while each title frame could wait out its 500 ms for
//! them (`make`). Stores and serialising keep the lock: the size asked for
//! must still be right when the bytes are written.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{HSTRING, Interface, PCWSTR};

static DIR: OnceLock<PathBuf> = OnceLock::new();

/// Keeps the pipeline library and the early list in `dir` from now on.
pub fn use_pipeline_cache(dir: PathBuf) {
    let _ = DIR.set(dir);
}

/// Host pipelines created, loaded from the library, and title pipelines
/// started at creation, since the start.
pub(crate) static MADE: AtomicU64 = AtomicU64::new(0);
pub(crate) static LOADED: AtomicU64 = AtomicU64::new(0);
pub(crate) static EARLY: AtomicU64 = AtomicU64::new(0);

/// A pipeline library and the bytes it was made from.
struct Part {
    library: ID3D12PipelineLibrary1,
    /// The blob the library was made from: it must outlive the library.
    _blob: Blob,
}

struct Library {
    device: ID3D12Device1,
    /// The libraries saved whole, oldest first, never stored into: each
    /// was the pipelines stored since the one before.
    layers: Vec<Part>,
    /// Digests of their saved bytes, for the pre-build's list.
    digests: Vec<blake3::Hash>,
    /// The pipelines stored since the newest layer was saved, in earlier
    /// runs too.
    top: Part,
    /// A `top` this big is saved as a layer of its own and a new one
    /// started, so saves of `top` stay small: `LAYER_AT`, or another in
    /// tests.
    layer_at: usize,
    /// The layers' saved bytes, in all.
    layer_bytes: usize,
    /// Files a save could not write, by name, from the first it could not
    /// (layers among them are kept nowhere else): written again by the
    /// next save, before its own.
    unwritten: Vec<(String, Vec<u8>)>,
    /// Pipelines stored in `top` since its last save, and when that was in
    /// this run.
    added: u64,
    saved: Option<std::time::Instant>,
    /// The early list's last save in this run.
    early_saved: Option<std::time::Instant>,
    /// Title pipelines the pre-build put in the library or found there, by
    /// key, and whether that list changed since the last save.
    prebuilt: HashSet<String>,
    prebuilt_changed: bool,
}

// SAFETY: D3D12 objects are free-threaded (a pipeline library with the
// exception `NAMES` takes care of).
unsafe impl Send for Library {}

/// Names one thread at a time holds.
struct Names {
    held: Mutex<Option<HashSet<String>>>,
    released: Condvar,
}

/// A name held until this is dropped.
struct Held<'a> {
    names: &'a Names,
    name: &'a str,
}

impl Names {
    const fn new() -> Names {
        Names {
            held: Mutex::new(None),
            released: Condvar::new(),
        }
    }

    /// Holds `name`, once no other thread does.
    fn hold<'a>(&'a self, name: &'a str) -> Held<'a> {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        while held.as_ref().is_some_and(|h| h.contains(name)) {
            held = self.released.wait(held).unwrap_or_else(|e| e.into_inner());
        }
        held.get_or_insert_default().insert(name.to_owned());
        Held { names: self, name }
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let mut held = self.names.held.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(h) = held.as_mut() {
            h.remove(self.name);
        }
        drop(held);
        self.names.released.notify_all();
    }
}

/// Pipelines being loaded, or made and stored.
static NAMES: Names = Names::new();

/// The pipelines stored since the newest layer was saved, and the name it
/// is renamed to while mapped ([`Blob::map`]).
const TOP_FILES: (&str, &str) = ("host-pipelines.recent.bin", "host-pipelines.recent.loaded.bin");
/// The first layer's name to rename to while mapped: it was the one file
/// that saves replaced.
const FIRST_LAYER_ASIDE: &str = "host-pipelines.loaded.bin";
/// The size of `top` from which it is saved as a layer: its saves wait at
/// most about a minute between them.
const LAYER_AT: usize = 64 << 20;
const EARLY_FILE: &str = "early-pipelines.txt";
const PREBUILT_FILE: &str = "prebuilt-pipelines.txt";
/// Title pipelines listed for an early start, at most.
const EARLY_MAX: usize = 8192;

/// The file of layer `i`, oldest first.
fn layer_file(i: usize) -> String {
    match i {
        0 => "host-pipelines.bin".into(),
        i => format!("host-pipelines.{i}.bin"),
    }
}

fn library() -> Option<&'static Mutex<Library>> {
    static LIBRARY: OnceLock<Option<Mutex<Library>>> = OnceLock::new();
    LIBRARY
        .get_or_init(|| {
            let device = crate::host::host()?.device.cast::<ID3D12Device1>().ok()?;
            let dir = DIR.get();
            let read = |file| dir.and_then(|d| std::fs::read(d.join(file)).ok());
            // Layers are never written over once saved (but one the host
            // rejected), so only the first, from before, is renamed aside.
            let layer = |i: usize| {
                let file = layer_file(i);
                dir.and_then(|d| Blob::map(d, (&file, if i == 0 { FIRST_LAYER_ASIDE } else { &file })))
            };
            let top = dir.and_then(|d| Blob::map(d, TOP_FILES)).unwrap_or_default();
            let mut library = Library::open(&device, (0..).map_while(layer), top);
            // The pre-build's list, if it was saved with these bytes.
            if let (Some(l), Some(list)) = (library.as_mut(), read(PREBUILT_FILE)) {
                l.prebuilt = listed(&list, &tag(&l.digests, &l.top._blob));
            }
            if library.is_none() {
                tracing::warn!("no host pipeline library: pipelines are not kept");
            }
            library.map(Mutex::new)
        })
        .as_ref()
}

/// A library's bytes: mapped from its file (not copied into our memory,
/// where gigabytes of it counted against the host's commit limit), or
/// owned.
enum Blob {
    Owned(Vec<u8>),
    Mapped(*const u8, usize),
}

// SAFETY: a read-only view, never written, unmapped only on drop.
unsafe impl Send for Blob {}

impl Default for Blob {
    fn default() -> Self {
        Blob::Owned(Vec::new())
    }
}

impl std::ops::Deref for Blob {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Blob::Owned(v) => v,
            // SAFETY: a mapped read-only view of `len` bytes, live until drop.
            Blob::Mapped(at, len) => unsafe { std::slice::from_raw_parts(*at, *len) },
        }
    }
}

impl Drop for Blob {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::{MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile};
        if let Blob::Mapped(at, _) = *self {
            // SAFETY: our view.
            unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: at as *mut _ }) };
        }
    }
}

impl Blob {
    /// The library saved in `dir` under `files.0`, mapped. The file is then
    /// renamed aside (to `files.1`, which the view keeps alive), so a save
    /// writes a new file instead of replacing one that is mapped; with no
    /// saved file, the one renamed aside by the last run.
    fn map(dir: &std::path::Path, files: (&str, &str)) -> Option<Blob> {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_READ, MapViewOfFile, PAGE_READONLY};
        const GENERIC_READ: u32 = 0x8000_0000;
        const DELETE: u32 = 0x1_0000;
        const SHARE_READ_DELETE: u32 = 1 | 4;
        let (saved, aside) = (dir.join(files.0), dir.join(files.1));
        let path = if saved.exists() { saved } else { aside.clone() };
        let file = std::fs::OpenOptions::new()
            .read(true)
            .access_mode(GENERIC_READ | DELETE)
            .share_mode(SHARE_READ_DELETE)
            .open(&path)
            .ok()?;
        let len = file.metadata().ok()?.len() as usize;
        if len == 0 {
            return None;
        }
        // SAFETY: an open file; the mapping holds it after the handle goes.
        let mapping = unsafe {
            CreateFileMappingW(file.as_raw_handle() as _, std::ptr::null(), PAGE_READONLY, 0, 0, std::ptr::null())
        };
        if mapping.is_null() {
            return None;
        }
        // SAFETY: a mapping of the whole file; the view keeps it alive.
        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0) };
        // SAFETY: our handle; the view holds the section.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(mapping) };
        if view.Value.is_null() {
            return None;
        }
        if path != aside
            && let Err(e) = std::fs::rename(&path, &aside)
        {
            tracing::warn!(error = %e, "host pipeline library not renamed aside: the next save may fail");
        }
        Some(Blob::Mapped(view.Value as *const u8, len))
    }
}

impl Part {
    /// The library in `blob`, or an empty one if the host rejects the blob
    /// (an adapter or driver change, damage). `top`: the pipelines stored
    /// since the library's save, else the library as saved.
    fn open(device: &ID3D12Device1, blob: Blob, top: bool) -> Option<Part> {
        let make = |bytes: &[u8]| -> windows::core::Result<ID3D12PipelineLibrary1> {
            // SAFETY: the bytes outlive the library (kept beside it).
            unsafe { device.CreatePipelineLibrary::<ID3D12PipelineLibrary>(bytes)?.cast() }
        };
        if !blob.is_empty() {
            let started = std::time::Instant::now();
            match make(&blob) {
                Ok(library) => {
                    let ms = started.elapsed().as_millis() as u64;
                    match top {
                        true => tracing::info!(bytes = blob.len(), ms, "recent host pipelines loaded"),
                        false => tracing::info!(bytes = blob.len(), ms, "host pipeline library loaded"),
                    }
                    return Some(Part { library, _blob: blob });
                }
                Err(e) if top => tracing::info!(error = %e, "recent host pipelines rejected"),
                Err(e) => tracing::info!(error = %e, "host pipeline library rejected; starting an empty one"),
            }
        } else if !top {
            tracing::info!("no host pipeline library yet; starting an empty one");
        }
        match empty(device) {
            Ok(library) => Some(Part { library, _blob: Blob::default() }),
            Err(e) => {
                tracing::info!(error = %e, "empty host pipeline library refused: pipelines are not kept");
                None
            }
        }
    }
}

/// A new empty library, asked for with a null blob of length 0 as Direct3D 12
/// documents. An empty slice's pointer is dangling, not null, and
/// vkd3d-proton refuses it with `E_INVALIDARG`, so under Wine no library was
/// ever made (`docs/TODO/fixed/pipeline-library-wine.md`).
pub(super) fn empty(device: &ID3D12Device1) -> windows::core::Result<ID3D12PipelineLibrary1> {
    let mut out = std::ptr::null_mut();
    // SAFETY: a null blob of length 0 asks for a new empty library; on success
    // `out` holds one owned reference, which `from_raw` takes over.
    unsafe {
        (Interface::vtable(device).CreatePipelineLibrary)(
            Interface::as_raw(device),
            std::ptr::null(),
            0,
            &ID3D12PipelineLibrary::IID,
            &mut out,
        )
        .ok()?;
        ID3D12PipelineLibrary::from_raw(out).cast()
    }
}

impl Library {
    /// The library of the saved `layers`, oldest first, up to the first the
    /// host rejects (with the later ones, saved over it; the next layer is
    /// saved in its place), and of the pipelines stored since in `top`.
    fn open(device: &ID3D12Device1, layers: impl Iterator<Item = Blob>, top: Blob) -> Option<Library> {
        let mut parts = Vec::new();
        for blob in layers {
            let part = Part::open(device, blob, false)?;
            if part._blob.is_empty() {
                break;
            }
            parts.push(part);
        }
        Some(Library {
            device: device.clone(),
            digests: parts.iter().map(|p| blake3::hash(&p._blob)).collect(),
            layer_bytes: parts.iter().map(|p| p._blob.len()).sum(),
            layers: parts,
            top: Part::open(device, top, true)?,
            layer_at: LAYER_AT,
            unwritten: Vec::new(),
            added: 0,
            saved: None,
            early_saved: None,
            prebuilt: HashSet::new(),
            prebuilt_changed: false,
        })
    }
}

/// What the pre-build's list holds for: the library's bytes (digests of
/// its layers, and the pipelines stored since), and what names its
/// pipelines (the translation, as the shader cache keys it; the host
/// descriptions).
fn tag(layers: &[blake3::Hash], top: &[u8]) -> String {
    let limit = victory_shader::emit::loop_limit().to_le_bytes();
    let translator = victory_shader::SOURCE_HASH.as_bytes();
    let mut h = blake3::Hasher::new();
    let layers: Vec<u8> = layers.iter().flat_map(|d| *d.as_bytes()).collect();
    for part in [
        &layers[..],
        top,
        translator,
        include_bytes!("../shader_cache.rs"),
        &limit,
        include_bytes!("host.rs"),
        include_bytes!("library.rs"),
    ] {
        h.update(&(part.len() as u64).to_le_bytes());
        h.update(part);
    }
    h.finalize().to_hex().to_string()
}

/// The pre-build's list as saved: the tag it holds for, then its keys.
fn list(tag: &str, keys: &HashSet<String>) -> String {
    let keys = keys.iter().map(String::as_str);
    std::iter::once(tag).chain(keys).collect::<Vec<_>>().join("\n")
}

/// The keys of a saved list, if it holds for `tag` (else none).
fn listed(list: &[u8], tag: &str) -> HashSet<String> {
    let list = String::from_utf8_lossy(list);
    let mut lines = list.lines();
    match lines.next() == Some(tag) {
        true => lines.map(str::to_owned).collect(),
        false => HashSet::new(),
    }
}

/// Whether the pre-build has the title pipeline `key` in the library.
pub(crate) fn prebuilt(key: &str) -> bool {
    library().is_some_and(|l| l.lock().unwrap_or_else(|e| e.into_inner()).prebuilt.contains(key))
}

/// The pre-build has the title pipeline `key` in the library now.
pub(crate) fn note_prebuilt(key: String) {
    if let Some(l) = library() {
        let mut l = l.lock().unwrap_or_else(|e| e.into_inner());
        l.prebuilt_changed |= l.prebuilt.insert(key);
    }
}

/// A pipeline's name in the library: the hash of what its host
/// description holds.
pub(crate) fn name(kind: &str, root: &[u8], code: &[&[u8]], state: &str) -> String {
    let mut h = blake3::Hasher::new();
    for part in [kind.as_bytes(), root].into_iter().chain(code.iter().copied()).chain([state.as_bytes()]) {
        h.update(&(part.len() as u64).to_le_bytes());
        h.update(part);
    }
    h.finalize().to_hex()[..32].to_owned()
}

/// The pipeline named `name`: loaded from the library by `load` if it is
/// there with the same description, else made by `create` and stored. A
/// name asked for by several threads is loaded or made by one at a time
/// (the others then find it in the library); different names overlap.
/// Without a name it is made, neither loaded nor stored (a pipeline with
/// static samplers, `super::samplers`).
#[cfg_attr(feature = "diagnostics", track_caller)]
pub(crate) fn pipeline(
    name: Option<&str>,
    load: impl Fn(&ID3D12PipelineLibrary1, PCWSTR) -> windows::core::Result<ID3D12PipelineState>,
    create: impl FnOnce() -> windows::core::Result<ID3D12PipelineState>,
) -> windows::core::Result<ID3D12PipelineState> {
    crate::ledger::probe(|| match name {
        Some(name) => pipeline_here(name, load, create),
        None => {
            #[cfg(feature = "diagnostics")]
            LAST.set(Some(("unstored".to_owned(), false)));
            MADE.fetch_add(1, Ordering::Relaxed);
            create()
        }
    })
}

fn pipeline_here(
    name: &str,
    load: impl Fn(&ID3D12PipelineLibrary1, PCWSTR) -> windows::core::Result<ID3D12PipelineState>,
    create: impl FnOnce() -> windows::core::Result<ID3D12PipelineState>,
) -> windows::core::Result<ID3D12PipelineState> {
    #[cfg(feature = "diagnostics")]
    LAST.set(Some((name.to_owned(), true)));
    let Some(library) = library() else {
        MADE.fetch_add(1, Ordering::Relaxed);
        return create();
    };
    find_or_make(library, name, load, create)
}

/// [`pipeline`] in `library`: loaded from its layers, oldest first, or
/// from the pipelines stored since, else made and stored with those.
fn find_or_make(
    library: &Mutex<Library>,
    name: &str,
    load: impl Fn(&ID3D12PipelineLibrary1, PCWSTR) -> windows::core::Result<ID3D12PipelineState>,
    create: impl FnOnce() -> windows::core::Result<ID3D12PipelineState>,
) -> windows::core::Result<ID3D12PipelineState> {
    let wide = HSTRING::from(name);
    let _held = NAMES.hold(name);
    // The interfaces alone under the lock: loads take up to seconds. Their
    // blobs live as long as the library (layers are only added).
    let parts: Vec<_> = {
        let l = library.lock().unwrap_or_else(|e| e.into_inner());
        l.layers.iter().chain([&l.top]).map(|p| p.library.clone()).collect()
    };
    for part in &parts {
        if let Ok(pso) = load(part, PCWSTR(wide.as_ptr())) {
            LOADED.fetch_add(1, Ordering::Relaxed);
            return Ok(pso);
        }
    }
    // Compiled outside the lock: compiles take up to seconds.
    #[cfg(feature = "diagnostics")]
    LAST.set(Some((name.to_owned(), false)));
    let pso = create()?;
    MADE.fetch_add(1, Ordering::Relaxed);
    let mut l = library.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: a live pipeline; a name already stored (a description that
    // differs) is refused, which leaves the library as it was.
    if unsafe { l.top.library.StorePipeline(PCWSTR(wide.as_ptr()), &pso) }.is_ok() {
        l.added += 1;
    }
    Ok(pso)
}

#[cfg(feature = "diagnostics")]
thread_local! {
    /// This thread's last pipeline: its name, and whether it was loaded
    /// (else made), for the pipeline log (diagnostics).
    pub(crate) static LAST: std::cell::Cell<Option<(String, bool)>> =
        const { std::cell::Cell::new(None) };
}

/// The least time between two saves of one file during play.
const SAVE_EVERY: std::time::Duration = std::time::Duration::from_secs(20);

/// Whether `bytes` of pipelines, last saved `since` ago in this run (not
/// yet: none), are saved now: at most every `SAVE_EVERY`, many less often
/// (one second per MiB: a save copies all of them), at once if `now`.
fn due(now: bool, bytes: usize, since: Option<std::time::Duration>) -> bool {
    let wait = std::time::Duration::from_secs((bytes >> 20) as u64).max(SAVE_EVERY);
    now || since.is_none_or(|t| t >= wait)
}

impl Library {
    /// The files a save writes now, by name: none unless pipelines were
    /// stored (or listed by the pre-build) since the last save and it is
    /// [`due`]; else those stored since the newest layer, as a layer of
    /// their own once they reach `layer_at` (then none stored since), and
    /// the pre-build's list, for the bytes the next start reads.
    fn saves(&mut self, now: bool) -> Vec<(String, Vec<u8>)> {
        let since = self.saved.map(|t| t.elapsed());
        let stored = self.added > 0 || self.prebuilt_changed;
        if !stored && self.unwritten.is_empty() || !due(now, 0, since) {
            return Vec::new();
        }
        // Layers a save could not write go first, again: those after them
        // name them.
        let mut files = std::mem::take(&mut self.unwritten);
        // SAFETY: plain query.
        let size = unsafe { self.top.library.GetSerializedSize() };
        crate::ledger::set(crate::ledger::Owner::PipelineLibrary, (self.layer_bytes + size) as i64);
        // Waits no longer than a part about to be saved as a layer: one that
        // grows faster than the wait would else never be due.
        if !stored || !due(now, size.min(self.layer_at), since) {
            return files;
        }
        // Short of memory, the save waits: an abort would lose the run.
        let mut bytes = Vec::new();
        if bytes.try_reserve_exact(size).is_err() {
            tracing::warn!(size, "host pipeline library not saved now: no memory for its copy");
            return files;
        }
        bytes.resize(size, 0u8);
        // SAFETY: a buffer of the size the library asks for.
        if let Err(e) = unsafe { self.top.library.Serialize(&mut bytes) } {
            tracing::warn!(error = %e, "host pipeline library not serialised");
            return files;
        }
        self.added = 0;
        self.prebuilt_changed = false;
        self.saved = Some(std::time::Instant::now());
        let fresh = (size >= self.layer_at).then(|| Part::open(&self.device, Blob::default(), true)).flatten();
        match fresh {
            // Kept as it is (other threads may be loading from it), and
            // never stored into again.
            Some(fresh) => {
                self.layers.push(std::mem::replace(&mut self.top, fresh));
                self.digests.push(blake3::hash(&bytes));
                self.layer_bytes += bytes.len();
                files.push((layer_file(self.layers.len() - 1), bytes));
                files.push((TOP_FILES.0.into(), Vec::new()));
            }
            None => files.push((TOP_FILES.0.into(), bytes)),
        }
        if !self.prebuilt.is_empty() {
            // The last file: what the next start reads as stored since the
            // newest layer.
            let top = &files.last().expect("a file").1;
            let list = list(&tag(&self.digests, top), &self.prebuilt);
            files.push((PREBUILT_FILE.into(), list.into_bytes()));
        }
        files
    }
}

/// Writes the pipelines stored since their last save ([`Library::saves`]),
/// and the early list if it changed, at most every `SAVE_EVERY` (or `now`).
pub(crate) fn save(now: bool) {
    use std::sync::TryLockError;
    // One save at a time, copy to write: an older copy written after a
    // newer one would lose what came between. One during play skips.
    static SAVING: Mutex<()> = Mutex::new(());
    let (Some(dir), Some(library)) = (DIR.get(), library()) else { return };
    let _saving = match SAVING.try_lock() {
        Ok(held) => held,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) if now => SAVING.lock().unwrap_or_else(|e| e.into_inner()),
        Err(TryLockError::WouldBlock) => return,
    };
    let (mut files, early) = {
        let mut l = library.lock().unwrap_or_else(|e| e.into_inner());
        let early = (now || due(false, 0, l.early_saved.map(|t| t.elapsed())))
            && USED_CHANGED.swap(false, Ordering::Relaxed);
        if early {
            l.early_saved = Some(std::time::Instant::now());
        }
        (l.saves(now), early)
    };
    if files.is_empty() && !early {
        return;
    }
    let bytes = files.first().map_or(0, |(_, b)| b.len());
    let used = USED.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(Used::list).unwrap_or_default();
    if early {
        files.push((EARLY_FILE.into(), used.join("\n").into_bytes()));
    }
    if let Err((e, unwritten)) = write_files(dir, &mut files) {
        let names: Vec<_> = unwritten.iter().map(|(name, _)| name.clone()).collect();
        tracing::warn!(error = %e, ?names, "host pipeline library not saved now; the next save tries again");
        let mut l = library.lock().unwrap_or_else(|e| e.into_inner());
        let later = std::mem::replace(&mut l.unwritten, unwritten);
        l.unwritten.extend(later);
        // The next try waits as a save would.
        l.saved = Some(std::time::Instant::now());
        return;
    }
    let (created, distinct) = created();
    let (shaders_cached, shaders_translated) = crate::shader_cache::counts();
    tracing::info!(
        files = ?files.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(),
        bytes,
        early = used.len(),
        made = MADE.load(Ordering::Relaxed),
        loaded = LOADED.load(Ordering::Relaxed),
        started_early = EARLY.load(Ordering::Relaxed),
        created,
        distinct,
        shaders_cached,
        shaders_translated,
        "host pipeline library saved"
    );
}

/// Writes `files` (name, bytes) into `dir` in order, the newest of each
/// name alone (one left from a failed save goes where its name comes
/// last). On a failure, the error and the files not written, from the
/// one that failed: they go again, first, with the next save (a layer is
/// kept nowhere else); `files` keeps those written.
#[allow(clippy::type_complexity)]
fn write_files(
    dir: &std::path::Path,
    files: &mut Vec<(String, Vec<u8>)>,
) -> Result<(), (std::io::Error, Vec<(String, Vec<u8>)>)> {
    let mut seen = HashSet::new();
    let mut newest: Vec<_> = files.drain(..).rev().filter(|(name, _)| seen.insert(name.clone())).collect();
    newest.reverse();
    *files = newest;
    if let Err(e) = std::fs::create_dir_all(dir) {
        return Err((e, std::mem::take(files)));
    }
    let failed = (files.iter().enumerate())
        .find_map(|(i, (name, bytes))| write_atomically(&dir.join(name), bytes).err().map(|e| (i, e)));
    match failed {
        Some((i, e)) => Err((e, files.split_off(i))),
        None => Ok(()),
    }
}

/// Writes `bytes` to a temporary file beside `path`, then renames it over
/// `path`: a reader never sees a part. Serialised so concurrent worker and
/// shutdown saves do not race on the same staging file or target rename.
fn write_atomically(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::sync::atomic::AtomicU64;
    static WRITING: Mutex<()> = Mutex::new(());
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let _guard = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".tmp-{}-{n}", std::process::id()));
    let tmp = path.with_file_name(name);
    let res = std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, path));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Title pipelines created, and their distinct keys.
static CREATED: Mutex<(u64, Option<HashSet<String>>)> = Mutex::new((0, None));

/// The title created a pipeline with `key`.
pub(crate) fn note_created(key: &str) {
    let mut created = CREATED.lock().unwrap_or_else(|e| e.into_inner());
    created.0 += 1;
    created.1.get_or_insert_with(HashSet::new).insert(key.to_owned());
}

/// Title pipelines created so far, and how many distinct ones.
fn created() -> (u64, usize) {
    let created = CREATED.lock().unwrap_or_else(|e| e.into_inner());
    (created.0, created.1.as_ref().map_or(0, HashSet::len))
}

/// Title pipeline keys drawn or dispatched with: in earlier runs (the
/// list as loaded), and in this one.
#[derive(Default)]
struct Used {
    before: HashSet<String>,
    now: HashSet<String>,
}

impl Used {
    /// The list to keep: this run's keys, then earlier runs' others, at
    /// most `EARLY_MAX` (the oldest go once it is full).
    fn list(&self) -> Vec<String> {
        let earlier = self.before.iter().filter(|k| !self.now.contains(*k));
        self.now.iter().chain(earlier).take(EARLY_MAX).cloned().collect()
    }
}

static USED: Mutex<Option<Used>> = Mutex::new(None);
static USED_CHANGED: AtomicBool = AtomicBool::new(false);

fn used() -> std::sync::MutexGuard<'static, Option<Used>> {
    let mut used = USED.lock().unwrap_or_else(|e| e.into_inner());
    if used.is_none() {
        let listed = DIR
            .get()
            .and_then(|d| std::fs::read_to_string(d.join(EARLY_FILE)).ok())
            .unwrap_or_default();
        let before: HashSet<String> = listed.lines().filter(|l| !l.is_empty()).map(str::to_owned).collect();
        tracing::info!(pipelines = before.len(), "title pipelines to start early");
        *used = Some(Used { before, now: HashSet::new() });
    }
    used
}

/// Reads the early list now if not yet, so a save keeps it (a pre-build
/// asks for no title pipeline).
pub(crate) fn keep_early_list() {
    drop(used());
}

/// Whether the title pipeline with `key` was drawn with in an earlier run.
pub(crate) fn wanted_early(key: &str) -> bool {
    used().as_ref().is_some_and(|u| u.before.contains(key))
}

/// The title pipeline with `key` was drawn or dispatched with.
pub(crate) fn note_used(key: &str) {
    if used().get_or_insert_with(Used::default).now.insert(key.to_owned()) {
        USED_CHANGED.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_change_with_what_goes_into_the_pipeline() {
        let a = name("graphics", b"root", &[b"vs", b"ps"], "state");
        assert_eq!(a, name("graphics", b"root", &[b"vs", b"ps"], "state"));
        assert_ne!(a, name("graphics", b"root", &[b"vs", b"ps2"], "state"));
        assert_ne!(a, name("graphics", b"root", &[b"vs", b"ps"], "state2"));
        assert_ne!(a, name("graphics", b"root2", &[b"vs", b"ps"], "state"));
        assert_ne!(a, name("mesh", b"root", &[b"vs", b"ps"], "state"));
        // Parts do not run into each other.
        assert_ne!(a, name("graphics", b"root", &[b"vsp", b"s"], "state"));
    }

    /// This run's keys stay in the list; earlier runs' fill it up to the cap.
    #[test]
    fn the_early_list_keeps_this_run_first() {
        let keys = |r: std::ops::Range<usize>| r.map(|i| format!("{i:032x}")).collect::<HashSet<_>>();
        let used = Used { before: keys(0..EARLY_MAX), now: keys(EARLY_MAX - 10..EARLY_MAX + 10) };
        let list = used.list();
        assert_eq!(list.len(), EARLY_MAX);
        assert!(used.now.iter().all(|k| list.contains(k)));
        assert_eq!(list.iter().collect::<HashSet<_>>().len(), EARLY_MAX, "no key twice");
    }

    /// The pre-build's list holds only for the library bytes it was
    /// saved with.
    #[test]
    fn the_prebuilt_list_holds_for_its_library_only() {
        let keys: HashSet<String> = ["a".repeat(32), "b".repeat(32)].into();
        let layers = [blake3::hash(b"library")];
        let saved = list(&tag(&layers, b"stored since"), &keys);
        assert_eq!(listed(saved.as_bytes(), &tag(&layers, b"stored since")), keys);
        assert!(listed(saved.as_bytes(), &tag(&[blake3::hash(b"library2")], b"stored since")).is_empty());
        assert!(listed(saved.as_bytes(), &tag(&[layers[0], layers[0]], b"stored since")).is_empty());
        assert!(listed(saved.as_bytes(), &tag(&layers, b"stored since, more")).is_empty());
        assert!(listed(b"", &tag(&layers, b"stored since")).is_empty());
    }

    #[test]
    fn different_names_are_held_at_the_same_time() {
        static NAMES: Names = Names::new();
        // Each thread holds its name until every thread holds its own.
        let all = std::sync::Barrier::new(8);
        std::thread::scope(|s| {
            for i in 0..8 {
                let all = &all;
                s.spawn(move || {
                    let name = format!("pipeline {i}");
                    let _held = NAMES.hold(&name);
                    all.wait();
                });
            }
        });
        assert!(NAMES.held.lock().unwrap().as_ref().unwrap().is_empty());
    }

    #[test]
    fn one_name_is_held_by_one_thread_at_a_time() {
        static NAMES: Names = Names::new();
        static INSIDE: AtomicU64 = AtomicU64::new(0);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    for _ in 0..500 {
                        let _held = NAMES.hold("pipeline");
                        assert_eq!(INSIDE.fetch_add(1, Ordering::SeqCst), 0);
                        std::hint::spin_loop();
                        INSIDE.fetch_sub(1, Ordering::SeqCst);
                    }
                });
            }
        });
        // A holder that panics lets go of it.
        let panicked = std::thread::spawn(|| {
            let _held = NAMES.hold("pipeline");
            panic!("on purpose");
        });
        assert!(panicked.join().is_err());
        drop(NAMES.hold("pipeline"));
    }

    /// The code of a compute shader that holds its root signature, one per
    /// `i`; none without a shader compiler.
    fn compute_code(i: usize) -> Option<Vec<u8>> {
        use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
        use windows::core::s;
        let source = format!(
            "#define RS \"UAV(u0)\"\nRWByteAddressBuffer b : register(u0);\n\
             [RootSignature(RS)] [numthreads(1, 1, 1)] void main() {{ b.Store(0, b.Load(4) * {i} + {i}); }}"
        );
        let mut blob = None;
        // SAFETY: the source outlives the call; the blob is read within it.
        unsafe {
            D3DCompile(source.as_ptr().cast(), source.len(), None, None, None, s!("main"), s!("cs_5_1"), 0, 0, &mut blob, None)
                .ok()?;
            let blob = blob?;
            Some(std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()).to_vec())
        }
    }

    /// A library saved whole after a pre-build (gigabytes); pipelines made
    /// a minute into a run, at world arrival (a few MiB), are saved within
    /// the run, which a save of the whole would not be for half an hour.
    /// Below `LAYER_AT` they wait at most about a minute.
    #[test]
    fn pipelines_made_in_play_are_due_within_a_run() {
        let minute = Some(std::time::Duration::from_secs(60));
        let library = 1700 << 20;
        assert!(due(false, 4 << 20, minute));
        assert!(!due(false, library, minute));
        assert!(due(false, library, None) && due(true, library, minute));
        assert!(!due(false, 4 << 20, Some(SAVE_EVERY / 2)));
        assert!(due(false, LAYER_AT - 1, Some(std::time::Duration::from_secs(64))));
    }

    /// Pipelines made in a run are saved during it as those stored since
    /// the newest layer, without the layers' pipelines, and load from there
    /// next time; once they reach `layer_at` they are saved as a layer and
    /// a new part started, in the run too. The next start loads every
    /// pipeline and makes none, a layer the host rejects is saved over, and
    /// the pre-build's list holds for what the next start reads.
    #[test]
    fn pipelines_made_in_a_run_are_saved_apart_and_load_next_time() {
        let Some(device) = crate::host::host().and_then(|h| h.device.cast::<ID3D12Device1>().ok()) else {
            println!("skipped: no host GPU");
            return;
        };
        let Some(codes) = (0..3).map(compute_code).collect::<Option<Vec<_>>>() else {
            println!("skipped: no shader compiler");
            return;
        };
        // SAFETY: the code holds its root signature.
        let root: ID3D12RootSignature = unsafe { device.CreateRootSignature(0, &codes[0]) }.unwrap();
        let desc = |i: usize| D3D12_COMPUTE_PIPELINE_STATE_DESC {
            // SAFETY: a borrowed pointer the description never releases.
            pRootSignature: unsafe { std::mem::transmute_copy(&root) },
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: codes[i].as_ptr().cast(), BytecodeLength: codes[i].len() },
            ..Default::default()
        };
        let name = |i: usize| HSTRING::from(format!("saved-apart-{i}"));
        let made = AtomicU64::new(0);
        let get = |l: &Mutex<Library>, i: usize| {
            find_or_make(
                l,
                &name(i).to_string(),
                // SAFETY: the description points at live data.
                |library, name| unsafe { library.LoadComputePipeline(name, &desc(i)) },
                || {
                    made.fetch_add(1, Ordering::Relaxed);
                    // SAFETY: as above.
                    unsafe { device.CreateComputePipelineState(&desc(i)) }
                },
            )
            .expect("a pipeline")
        };
        let made = || made.load(Ordering::Relaxed);
        let open = |layers: &[&[u8]], top: &[u8]| {
            let blob = |b: &[u8]| Blob::Owned(b.to_vec());
            Mutex::new(Library::open(&device, layers.iter().map(|b| blob(b)), blob(top)).expect("a library"))
        };
        let saves = |l: &Mutex<Library>, now| l.lock().unwrap().saves(now);
        let names = |files: &[(String, Vec<u8>)]| files.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>();
        let file = |files: &[(String, Vec<u8>)], name: &str| {
            files.iter().find(|(n, _)| n == name).expect("the file").1.clone()
        };
        let note = |l: &Mutex<Library>, key: &str| {
            let mut l = l.lock().unwrap();
            l.prebuilt.insert(key.into());
            l.prebuilt_changed = true;
        };
        let listed_at_start = |l: &Mutex<Library>, files: &[(String, Vec<u8>)]| {
            let l = l.lock().unwrap();
            listed(&file(files, PREBUILT_FILE), &tag(&l.digests, &l.top._blob))
        };
        let holds = |bytes: &[u8], i: usize| {
            let part = Part::open(&device, Blob::Owned(bytes.to_vec()), true).expect("a library");
            // SAFETY: the description points at live data.
            unsafe { part.library.LoadComputePipeline::<_, ID3D12PipelineState>(&name(i), &desc(i)) }.is_ok()
        };

        // No layer yet: pipeline 0 is saved as stored since, at once (no
        // save yet in this run), and loads from there.
        let first = open(&[], &[]);
        get(&first, 0);
        let played = saves(&first, false);
        assert_eq!(names(&played), [TOP_FILES.0]);
        get(&open(&[], &played[0].1), 0);
        assert_eq!(made(), 1, "loads from those stored since");
        // At `layer_at`, pipelines 0 and 1 are saved as the first layer,
        // with none stored since; this run still loads them.
        first.lock().unwrap().layer_at = 0;
        get(&first, 1);
        note(&first, "k0");
        let layered = saves(&first, true);
        assert_eq!(names(&layered), [layer_file(0), TOP_FILES.0.into(), PREBUILT_FILE.into()]);
        let layer = file(&layered, &layer_file(0));
        assert!(file(&layered, TOP_FILES.0).is_empty() && holds(&layer, 0) && holds(&layer, 1));
        get(&first, 0);
        get(&first, 1);
        assert_eq!(made(), 2);
        assert_eq!(listed_at_start(&open(&[&layer], &[]), &layered), ["k0".to_string()].into());

        // Over it, pipeline 2 is saved apart, without the layer's.
        let run = open(&[&layer], &[]);
        get(&run, 0);
        assert_eq!(made(), 2, "pipeline 0 loads from the layer");
        get(&run, 2);
        note(&run, "k1");
        let played = saves(&run, true);
        assert_eq!(names(&played), [TOP_FILES.0.to_string(), PREBUILT_FILE.into()], "apart, not the layer");
        let top = file(&played, TOP_FILES.0);
        assert!(holds(&top, 2) && !holds(&top, 0), "without the layer's pipelines");
        let next = open(&[&layer], &top);
        assert_eq!(listed_at_start(&next, &played), ["k1".to_string()].into());
        (0..3).for_each(|i| drop(get(&next, i)));
        assert_eq!(made(), 3, "all load");
        // What a save could not write goes with the next, first, also when
        // nothing was stored since.
        run.lock().unwrap().unwritten = vec![(layer_file(1), vec![1])];
        assert_eq!(names(&saves(&run, true)), [layer_file(1)]);
        assert!(saves(&run, true).is_empty());

        // A rejected layer and those after it are not used; the next layer
        // is saved in its place.
        let rejected = b"not a pipeline library".repeat(16);
        let over = open(&[&rejected, &layer], &top);
        assert!(over.lock().unwrap().layers.is_empty());
        over.lock().unwrap().layer_at = 0;
        note(&over, "k2");
        assert_eq!(names(&saves(&over, true))[0], layer_file(0));
    }

    /// A library's pipelines load on many threads at once, each with its
    /// own description (a load with another's is refused), while others are
    /// stored and the library is serialised.
    #[test]
    fn pipelines_load_on_many_threads_at_once() {
        const N: usize = 48;
        let Some(device) = crate::host::host().and_then(|h| h.device.cast::<ID3D12Device1>().ok())
        else {
            return; // no host GPU here
        };
        let Some(codes) = (0..2 * N).map(compute_code).collect::<Option<Vec<_>>>() else {
            return; // no shader compiler here
        };
        // SAFETY: the code holds its root signature.
        let root: ID3D12RootSignature =
            unsafe { device.CreateRootSignature(0, &codes[0]) }.unwrap();
        struct Shared(ID3D12Device1, ID3D12RootSignature, ID3D12PipelineLibrary1);
        // SAFETY: D3D12 objects are free-threaded.
        unsafe impl Sync for Shared {}
        impl Shared {
            fn desc(&self, code: &[u8]) -> D3D12_COMPUTE_PIPELINE_STATE_DESC {
                D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    // SAFETY: a borrowed pointer the description never releases.
                    pRootSignature: unsafe { std::mem::transmute_copy(&self.1) },
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: code.as_ptr().cast(),
                        BytecodeLength: code.len(),
                    },
                    ..Default::default()
                }
            }
            fn store(&self, i: usize, code: &[u8]) {
                let name = HSTRING::from(format!("p{i}"));
                // SAFETY: the description points at live data.
                unsafe {
                    let pso: ID3D12PipelineState =
                        self.0.CreateComputePipelineState(&self.desc(code)).unwrap();
                    self.2.StorePipeline(&name, &pso).unwrap();
                }
            }
            fn load(&self, i: usize, code: &[u8]) -> windows::core::Result<ID3D12PipelineState> {
                let name = HSTRING::from(format!("p{i}"));
                // SAFETY: as above.
                unsafe { self.2.LoadComputePipeline(&name, &self.desc(code)) }
            }
            fn serialized(&self) -> Vec<u8> {
                // SAFETY: a buffer of the size asked for; nothing is stored
                // meanwhile.
                unsafe {
                    let mut blob = vec![0; self.2.GetSerializedSize()];
                    self.2.Serialize(&mut blob).unwrap();
                    blob
                }
            }
        }
        let first = Part::open(&device, Blob::default(), false).expect("an empty library");
        let made = Shared(device.clone(), root.clone(), first.library.clone());
        (0..N).for_each(|i| made.store(i, &codes[i]));
        let again = Part::open(&device, Blob::Owned(made.serialized()), false).expect("the library again");
        let shared = Shared(device, root, again.library.clone());
        let stores = Mutex::new(());
        std::thread::scope(|s| {
            for t in 0..8 {
                let (shared, codes, stores) = (&shared, &codes, &stores);
                s.spawn(move || {
                    for i in (t..N).step_by(8) {
                        shared.load(i, &codes[i]).expect("a stored pipeline");
                        assert!(
                            shared.load(i, &codes[(i + 1) % N]).is_err(),
                            "another description"
                        );
                        assert!(shared.load(N + i, &codes[N + i]).is_err(), "not stored yet");
                        let _one = stores.lock().unwrap();
                        shared.store(N + i, &codes[N + i]);
                        shared.serialized();
                    }
                });
            }
        });
        for (i, code) in codes.iter().enumerate() {
            shared.load(i, code).expect("every pipeline");
        }
    }

    /// A saved library is mapped and renamed aside; a save then writes a
    /// new file while the old one stays mapped, and without a new file
    /// the next start maps the one aside.
    #[test]
    fn saved_libraries_map_and_saves_go_beside_them() {
        let dir = tempfile::tempdir().expect("a folder");
        let files = ("host-pipelines.bin", FIRST_LAYER_ASIDE);
        let (saved, aside) = (dir.path().join(files.0), dir.path().join(files.1));
        std::fs::write(&saved, b"first").expect("written");
        let blob = Blob::map(dir.path(), files).expect("mapped");
        assert_eq!(&blob[..], b"first");
        assert!(!saved.exists() && aside.exists());
        write_atomically(&saved, b"second").expect("a save while mapped");
        assert_eq!(&blob[..], b"first");
        drop(blob);
        let blob = Blob::map(dir.path(), files).expect("mapped again");
        assert_eq!(&blob[..], b"second");
        drop(blob);
        assert_eq!(&Blob::map(dir.path(), files).expect("the one aside")[..], b"second");
        // An empty file (pipelines stored since a save, none): nothing, not
        // the one aside.
        let (top, top_aside) = (dir.path().join(TOP_FILES.0), dir.path().join(TOP_FILES.1));
        std::fs::write(&top_aside, b"older").expect("written");
        std::fs::write(&top, b"").expect("written");
        assert!(Blob::map(dir.path(), TOP_FILES).is_none());
    }

    #[test]
    fn a_rejected_blob_gives_an_empty_library() {
        let Some(device) = crate::host::host().and_then(|h| h.device.cast::<ID3D12Device1>().ok()) else {
            return; // no host GPU here
        };
        for blob in [Blob::default(), Blob::Owned(b"not a pipeline library".repeat(16))] {
            let library = Part::open(&device, blob, false).expect("an empty library");
            assert!(library._blob.is_empty());
            // SAFETY: a plain query on a live library.
            let size = unsafe { library.library.GetSerializedSize() };
            assert!(size > 0);
            let mut bytes = vec![0; size];
            // SAFETY: a live library into a destination of its exact size.
            unsafe { library.library.Serialize(&mut bytes) }.expect("serialized");
            let reopened = Part::open(&device, Blob::Owned(bytes), false).expect("reopened");
            assert!(!reopened._blob.is_empty(), "its own serialized bytes were rejected");
        }
    }

    /// A save writes the newest file of each name, in order; from the first
    /// it cannot write, it hands back that one and those after.
    #[test]
    fn saves_write_the_newest_of_each_file_and_hand_back_the_rest() {
        let dir = tempfile::tempdir().expect("a folder");
        let file = |name: &str, b: u8| (name.to_string(), vec![b]);
        let mut files = vec![file("a", 1), file("b", 2), file("a", 3)];
        write_files(dir.path(), &mut files).expect("written");
        assert_eq!(files, [file("b", 2), file("a", 3)]);
        assert_eq!(std::fs::read(dir.path().join("a")).unwrap(), [3]);
        // A folder where a file goes: that file and those after it come back.
        std::fs::create_dir(dir.path().join("taken")).unwrap();
        let mut files = vec![file("c", 4), file("taken", 5), file("d", 6)];
        let (_, unwritten) = write_files(dir.path(), &mut files).expect_err("not written");
        assert_eq!((files, unwritten), (vec![file("c", 4)], vec![file("taken", 5), file("d", 6)]));
        assert!(!dir.path().join("d").exists());
        // No folder to write in: all come back.
        let mut files = vec![file("e", 7)];
        let (_, unwritten) = write_files(&dir.path().join("a").join("below a file"), &mut files).expect_err("no folder");
        assert_eq!((files, unwritten), (vec![], vec![file("e", 7)]));
    }

    #[test]
    fn concurrent_write_atomically_never_fails_or_truncates() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("host-pipelines.bin");
        let threads: Vec<_> = (0..4)
            .map(|t| {
                let target = target.clone();
                std::thread::spawn(move || {
                    let payload = vec![b'a' + t as u8; 4096];
                    for _ in 0..30 {
                        write_atomically(&target, &payload).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let final_bytes = std::fs::read(&target).unwrap();
        assert_eq!(final_bytes.len(), 4096);
        assert!(final_bytes.iter().all(|&b| b == final_bytes[0]));
    }
}
