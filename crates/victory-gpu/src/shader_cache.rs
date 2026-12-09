//! Translated shaders kept on disk: under the configured
//! cache folder, keyed by the container's content and by what the
//! translation depends on ([`build`]), so a changed translator never serves
//! an old translation, while rebuilding the rest of VIctory keeps them.
//! Each translator's entries are in a folder of their own, named by the
//! start of that key: older translators' folders can be deleted whole.
//! Entries go through `victory-pipeline`'s content-addressed cache, which
//! writes them atomically; an entry that does not read back is translated
//! again. A container that does not translate is kept too, with the reason,
//! so it is not tried again on every run.
//!
//! `victory translate --cache` fills the same cache ahead of a run, for the
//! device the title runs on ([`Device::host`]) with `--pipelines`, else
//! without a device at hand.
//!
//! The entry is our own encoding of [`HostShader`]; this file's text is part
//! of the key, so changing the encoding invalidates every entry.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use victory_pipeline::{Cache, Converter};
use victory_shader::emit::{HostShader, StaticSampler, UserData};
use victory_shader::{HwStage, RootType};

static CACHE: OnceLock<Cache> = OnceLock::new();
static HITS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);

/// Keeps translated shaders in a folder of `dir` from now on: the folder
/// of this translator, `None` if it cannot be opened.
pub fn use_shader_cache(dir: PathBuf) -> Option<PathBuf> {
    let dir = dir.join(&blake3::Hash::from(*build()).to_hex()[..16]);
    match Cache::open(&dir) {
        Ok(cache) => {
            tracing::info!(dir = %dir.display(), "shader cache");
            let _ = CACHE.set(cache);
            Some(dir)
        }
        Err(e) => {
            tracing::warn!(error = %e, "no shader cache");
            None
        }
    }
}

/// Shaders found in the cache and translated since the start.
pub fn counts() -> (u64, u64) {
    (HITS.load(Ordering::Relaxed), MISSES.load(Ordering::Relaxed))
}

/// What a translation depends on besides its container: the translator
/// (`victory_shader::SOURCE_HASH`: its sources, manifest, the lock file and
/// the compiler), the entry's encoding (this file's text) and the
/// translation settings (the loop limit, read marks and the plain
/// sub-dword store probe, which a diagnostics build can change at run time).
fn build() -> &'static [u8; 32] {
    static BUILD: OnceLock<[u8; 32]> = OnceLock::new();
    BUILD.get_or_init(|| {
        let limit = victory_shader::emit::loop_limit();
        if limit != victory_shader::emit::DEFAULT_LOOP_LIMIT {
            tracing::warn!(
                limit,
                "VICTORY_SHADER_LOOP_LIMIT: translated loops stop sooner"
            );
        }
        key(victory_shader::SOURCE_HASH, ENCODING, limit, [read_marks(), victory_shader::emit::plain_substores(), victory_shader::emit::no_lockstep()], victory_shader::emit::exchange_barriers())
    })
}

/// This file, whose `encode` and `decode` define the entries.
const ENCODING: &[u8] = include_bytes!("shader_cache.rs");

/// `switches`: read marks, the plain sub-dword store probe, the no-lockstep
/// probe.
fn key(translator: &str, encoding: &[u8], limit: u32, switches: [bool; 3], exchange_barriers: u8) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(translator.as_bytes());
    h.update(blake3::hash(encoding).as_bytes());
    h.update(&limit.to_le_bytes());
    h.update(&switches.map(u8::from));
    // Only a probe's value is hashed: the default keeps the keys it had.
    if exchange_barriers != 2 {
        h.update(&[exchange_barriers]);
    }
    // Likewise only a quality setting's value away from its default.
    if victory_shader::emit::no_rays() {
        h.update(b"no rays");
    }
    *h.finalize().as_bytes()
}

/// Whether translations mark the heap slots shaders read by index
/// (`descriptor::host::note_reads`): on unless `VICTORY_READ_MARKS=0`.
/// Without them the texture queue cannot tell the few slots shaders read
/// from the many they never do, and memory runs out before it reaches
/// them (problem placed-texture-slots). They cost GPU work on every heap
/// read (a load, an atomic where the bit is clear).
pub(crate) fn read_marks() -> bool {
    static READS: OnceLock<bool> = OnceLock::new();
    *READS.get_or_init(|| {
        let off = std::env::var_os("VICTORY_READ_MARKS").is_some_and(|v| v == "0");
        if off {
            tracing::warn!("VICTORY_READ_MARKS=0: shaders do not mark the heap slots they read");
        }
        !off
    })
}

/// What a device lacks that some translated shaders need: those are refused.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Lacks {
    /// Double-precision shader operations.
    pub doubles: bool,
    /// `SV_Barycentrics`.
    pub barycentrics: bool,
}

/// What of the device translations are made for: each has entries of its
/// own in the cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Device {
    /// Sampling with a least-level clamp is native.
    pub min_lod_clamp: bool,
    /// Mesh programs are made as compute (hosts without mesh shaders).
    pub mesh_as_compute: bool,
    /// A console wave of 64 is asked for as such (hosts without waves of
    /// 32).
    pub wave64_native: bool,
    /// What the device cannot run.
    pub lacks: Lacks,
}

impl Device {
    /// A device with these `caps`.
    fn of(caps: &crate::caps::Caps) -> Device {
        Device {
            min_lod_clamp: crate::caps::min_lod_clamp(caps),
            mesh_as_compute: !crate::caps::mesh_shaders(caps),
            wave64_native: crate::caps::wave64_native(caps),
            lacks: Lacks {
                doubles: !crate::caps::doubles(caps),
                barycentrics: !crate::caps::barycentrics(caps),
            },
        }
    }

    /// The device the title runs on, created on first use.
    pub fn host() -> Option<Device> {
        crate::host::host().map(|h| Device::of(&h.caps))
    }
}

/// The translation of a console shader container for `device`, from the
/// cache when there is one, and whether it came from there.
/// `thread_totals`: made for dispatches counted in threads
/// (`victory_shader::emit::Options`).
pub fn host_shader(container: &[u8], device: Device, thread_totals: bool) -> (Result<HostShader, String>, bool) {
    let Device { min_lod_clamp, mesh_as_compute, wave64_native, lacks } = device;
    let wave64_native = wave64_native || wave64_probe(container);
    // Writes through views mark their pages: copy-backs compare only those
    // (`crate::shadow::copy_back_marks`). Heap slots shaders pick by index
    // are marked read where [`read_marks`] says: the texture queue makes those first
    // (`descriptor::host::note_reads`).
    let options = victory_shader::emit::Options {
        view_marks: true,
        view_reads: read_marks(),
        view_reads_all: false,
        min_lod_clamp,
        mesh_as_compute,
        wave64_native,
        thread_totals,
        no_barycentrics: lacks.barycentrics,
        store_probe: crate::memory::store_probe(container),
        value_probe: None,
    };
    let translate = |c: &[u8]| {
        let shader = victory_shader::emit::translate_with(c, options).map_err(|e| e.to_string())?;
        runs_here(shader, lacks)
    };
    let (shader, hit) = match CACHE.get() {
        Some(cache) => cached(cache, build(), (options, lacks), container, translate),
        None => (translate(container), false),
    };
    // `VICTORY_DXOPT`: the optimizer's form, made after the cache so the
    // cache keeps the translation.
    #[cfg(windows)]
    let shader = shader.map(|mut s| {
        if let Some(d) = crate::dxopt::optimized(&s.dxil) {
            s.dxil = d;
        }
        s
    });
    (shader, hit)
}

/// Diagnostics: whether `VICTORY_PROBE_WAVE64` names this container's
/// program (first 16 hex of its hash) and the host can run waves of 64. Such
/// a program's console waves of 64 are asked for as waves of 64, not as two
/// halves of 32, to tell whether the halves form is what goes wrong. The
/// device bit of the cache key keeps those entries apart.
fn wave64_probe(container: &[u8]) -> bool {
    static PROGRAMS: OnceLock<Vec<String>> = OnceLock::new();
    let programs = PROGRAMS.get_or_init(|| {
        let named = std::env::var("VICTORY_PROBE_WAVE64").ok().filter(|_| cfg!(feature = "diagnostics"));
        named.map_or_else(Vec::new, |s| s.split(',').map(|h| h.trim().to_ascii_lowercase()).collect())
    });
    if programs.is_empty() {
        return false;
    }
    let can = crate::host::host().is_some_and(|h| h.caps.wave.is_some_and(|w| w.max >= 64));
    let hash = blake3::hash(container).to_hex();
    can && programs.iter().any(|p| p == &hash[..16])
}

/// `shader`, unless the device cannot run it.
fn runs_here(shader: HostShader, lacks: Lacks) -> Result<HostShader, String> {
    if lacks.doubles && victory_shader::emit::uses_doubles(&shader.dxil) {
        return Err("double-precision arithmetic is not supported by this device".into());
    }
    if lacks.barycentrics && victory_shader::emit::uses_barycentrics(&shader.dxil) {
        return Err("reading barycentrics is not supported by this device".into());
    }
    Ok(shader)
}

/// The cache entry's converter: the build and the container in, the
/// encoded translation (or refusal) out. `ran` tells a miss from a hit.
struct Translate<F> {
    translate: F,
    ran: AtomicBool,
    /// Bytes after the container in the input (the probed places).
    tail: usize,
}

impl<F: Fn(&[u8]) -> Result<HostShader, String> + Send + Sync> Converter for Translate<F> {
    fn id(&self) -> &'static str {
        "shader.dxil"
    }
    fn version(&self) -> u32 {
        // The build fingerprint in the input does the versioning.
        1
    }
    fn convert(&self, input: &[u8]) -> anyhow::Result<Vec<u8>> {
        self.ran.store(true, Ordering::Relaxed);
        Ok(encode(&(self.translate)(&input[33..input.len() - self.tail])))
    }
}

/// What of the device is in the cache key. `wave64_native` adds its bit only
/// where set: the device byte of a host without it does not depend on the
/// flag existing.
fn device_key(min_lod_clamp: bool, mesh_as_compute: bool, wave64_native: bool) -> u8 {
    u8::from(min_lod_clamp) | u8::from(mesh_as_compute) << 1 | u8::from(wave64_native) << 2
}

fn cached(
    cache: &Cache,
    build: &[u8; 32],
    (options, lacks): (victory_shader::emit::Options, Lacks),
    container: &[u8],
    translate: impl Fn(&[u8]) -> Result<HostShader, String> + Send + Sync,
) -> (Result<HostShader, String>, bool) {
    // The device's capability changes what translates: it is part of the
    // key, and so is the form made for dispatches counted in threads.
    let device = device_key(options.min_lod_clamp, options.mesh_as_compute, options.wave64_native)
        | u8::from(lacks.doubles) << 3
        | u8::from(lacks.barycentrics) << 4
        | u8::from(options.thread_totals) << 5
        // shortcut: not where the records go (`memory::mark_bytes`): a
        // diagnostics build that moves it needs a fresh cache.
        | u8::from(options.store_probe.is_some()) << 6
        | u8::from(options.store_probe.is_some_and(|p| p.loops)) << 7;
    // The places probed are part of the key too, after the container (none:
    // no bytes).
    let places: Vec<u8> = options
        .store_probe
        .filter(|p| p.places[0] != u32::MAX)
        .map_or_else(Vec::new, |p| p.places.iter().flat_map(|x| x.to_le_bytes()).collect());
    let input = [&build[..], &[device], container, &places[..]].concat();
    let converter = Translate {
        translate,
        ran: AtomicBool::new(false),
        tail: places.len(),
    };
    for _ in 0..2 {
        let path = match cache.get_or_convert(&converter, &input) {
            Ok(path) => path,
            Err(e) => {
                tracing::warn!(error = format!("{e:#}"), "shader cache entry not written");
                break;
            }
        };
        if let Some(shader) = std::fs::read(&path).ok().and_then(|b| decode(&b)) {
            let hit = !converter.ran.load(Ordering::Relaxed);
            let (counter, what) = if hit {
                (&HITS, "from the cache")
            } else {
                (&MISSES, "translated and cached")
            };
            counter.fetch_add(1, Ordering::Relaxed);
            tracing::debug!(path = %path.display(), "shader {what}");
            return (shader, hit);
        }
        tracing::debug!(path = %path.display(), "unreadable shader cache entry; translating again");
        let _ = std::fs::remove_file(&path);
    }
    MISSES.fetch_add(1, Ordering::Relaxed);
    ((converter.translate)(container), false)
}

const MAGIC: &[u8; 4] = b"VSH1";
/// A container that does not translate: the reason follows.
const REFUSED: &[u8; 4] = b"VSHE";
const STAGES: [HwStage; 8] = [
    HwStage::Ls,
    HwStage::Hs,
    HwStage::Es,
    HwStage::Gs,
    HwStage::Vs,
    HwStage::Ps,
    HwStage::Ms,
    HwStage::Cs,
];

fn root_code(r: RootType) -> u32 {
    match r {
        RootType::Constants => 0,
        RootType::Descriptor => 1,
        RootType::Table => 2,
        RootType::ImmediateSampler => 3,
        RootType::ResourceHeap => 4,
        RootType::SamplerHeap => 5,
        RootType::Other(x) => 6 + x,
    }
}

fn root_type(code: u32) -> RootType {
    match code {
        0 => RootType::Constants,
        1 => RootType::Descriptor,
        2 => RootType::Table,
        3 => RootType::ImmediateSampler,
        4 => RootType::ResourceHeap,
        5 => RootType::SamplerHeap,
        x => RootType::Other(x - 6),
    }
}

/// Little-endian words and length-prefixed lists; a refusal is its
/// reason's text.
fn encode(translation: &Result<HostShader, String>) -> Vec<u8> {
    let s = match translation {
        Ok(s) => s,
        Err(reason) => return [REFUSED.as_slice(), reason.as_bytes()].concat(),
    };
    // Every field by name: a field added to `HostShader` must be added here
    // (and to `decode`).
    let HostShader {
        stage,
        dxil,
        user_data,
        samplers,
        static_samplers,
        root_cbvs,
        root_srvs,
        root_uavs,
        memory,
        memory_writes,
        view_addresses,
        heap,
        heap_writes,
        view_marks,
        wave64_why,
        thread_totals,
    } = s;
    let mut out = MAGIC.to_vec();
    let word = |out: &mut Vec<u8>, v: u32| out.extend(v.to_le_bytes());
    let stage = STAGES.iter().position(|x| x == stage).unwrap_or(0) as u32;
    word(&mut out, stage);
    word(&mut out, dxil.len() as u32);
    out.extend(dxil);
    word(&mut out, user_data.len() as u32);
    for u in user_data {
        for v in [u.index, u32::from(u.slot), root_code(u.root), u.dword] {
            word(&mut out, v);
        }
    }
    word(&mut out, samplers.len() as u32);
    for sampler in samplers {
        for &v in sampler {
            word(&mut out, v);
        }
    }
    word(&mut out, static_samplers.len() as u32);
    for t in static_samplers {
        let [u, v, w] = t.address;
        let words = [
            t.filter,
            u,
            v,
            w,
            t.mip_lod_bias.to_bits(),
            t.max_anisotropy,
            t.comparison,
            t.border,
            t.min_lod.to_bits(),
            t.max_lod.to_bits(),
        ];
        for v in words {
            word(&mut out, v);
        }
    }
    for slots in [root_cbvs, root_srvs, root_uavs] {
        word(&mut out, slots.len() as u32);
        out.extend(slots);
    }
    word(
        &mut out,
        u32::from(*memory)
            | u32::from(*memory_writes) << 1
            | u32::from(*view_addresses) << 2
            | u32::from(*heap) << 3
            | u32::from(*heap_writes) << 4
            | u32::from(*view_marks) << 5,
    );
    let why = wave64_why.as_deref().unwrap_or_default().as_bytes();
    word(&mut out, why.len() as u32);
    out.extend(why);
    word(&mut out, thread_totals.unwrap_or(u32::MAX));
    out
}

fn decode(bytes: &[u8]) -> Option<Result<HostShader, String>> {
    struct Reader<'a>(&'a [u8]);
    impl<'a> Reader<'a> {
        fn take(&mut self, n: usize) -> Option<&'a [u8]> {
            let (head, rest) = self.0.split_at_checked(n)?;
            self.0 = rest;
            Some(head)
        }
        fn word(&mut self) -> Option<u32> {
            Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
        }
        fn list(&mut self) -> Option<Vec<u8>> {
            let n = self.word()? as usize;
            Some(self.take(n)?.to_vec())
        }
    }
    if let Some(reason) = bytes.strip_prefix(REFUSED) {
        return Some(Err(String::from_utf8(reason.to_vec()).ok()?));
    }
    let mut r = Reader(bytes);
    if r.take(4)? != MAGIC {
        return None;
    }
    let stage = *STAGES.get(r.word()? as usize)?;
    let dxil = r.list()?;
    let n = r.word()? as usize;
    let mut user_data = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        user_data.push(UserData {
            index: r.word()?,
            slot: u8::try_from(r.word()?).ok()?,
            root: root_type(r.word()?),
            dword: r.word()?,
        });
    }
    let n = r.word()? as usize;
    let mut samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        samplers.push([r.word()?, r.word()?, r.word()?, r.word()?]);
    }
    let n = r.word()? as usize;
    let mut static_samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        static_samplers.push(StaticSampler {
            filter: r.word()?,
            address: [r.word()?, r.word()?, r.word()?],
            mip_lod_bias: f32::from_bits(r.word()?),
            max_anisotropy: r.word()?,
            comparison: r.word()?,
            border: r.word()?,
            min_lod: f32::from_bits(r.word()?),
            max_lod: f32::from_bits(r.word()?),
        });
    }
    let root_cbvs = r.list()?;
    let root_srvs = r.list()?;
    let root_uavs = r.list()?;
    let memory = r.word()?;
    let why = String::from_utf8(r.list()?).ok()?;
    let thread_totals = Some(r.word()?).filter(|&at| at != u32::MAX);
    r.0.is_empty().then_some(Ok(HostShader {
        stage,
        dxil,
        user_data,
        samplers,
        static_samplers,
        root_cbvs,
        root_srvs,
        root_uavs,
        memory: memory & 1 != 0,
        memory_writes: memory & 2 != 0,
        view_addresses: memory & 4 != 0,
        heap: memory & 8 != 0,
        heap_writes: memory & 16 != 0,
        view_marks: memory & 32 != 0,
        wave64_why: (!why.is_empty()).then_some(why),
        thread_totals,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shader() -> HostShader {
        HostShader {
            stage: HwStage::Ps,
            dxil: b"DXBC and the rest".to_vec(),
            user_data: vec![UserData {
                index: 8,
                slot: 1,
                root: RootType::Table,
                dword: 0,
            }],
            samplers: vec![[0x400, 0xc0_0000, 0x18f0_0000, 0]],
            static_samplers: vec![StaticSampler::from_words([
                0x400,
                0xc0_0000,
                0x18f0_0000,
                0,
            ])],
            root_cbvs: vec![2],
            root_srvs: vec![0, 3],
            root_uavs: vec![4],
            memory: true,
            memory_writes: true,
            view_addresses: true,
            heap: true,
            heap_writes: true,
            view_marks: true,
            wave64_why: Some("why it needs waves of 64".into()),
            thread_totals: Some(12),
        }
    }

    #[test]
    fn a_translation_without_a_wave64_reason_comes_back() {
        let plain = Ok(HostShader {
            wave64_why: None,
            thread_totals: None,
            ..shader()
        });
        assert_eq!(decode(&encode(&plain)), Some(plain));
    }

    /// Translation options: least-level clamp, mesh as compute, waves of 64.
    fn opts(min_lod_clamp: bool, mesh_as_compute: bool, wave64_native: bool) -> victory_shader::emit::Options {
        victory_shader::emit::Options { min_lod_clamp, mesh_as_compute, wave64_native, ..Default::default() }
    }

    /// Each capability that changes translations is the device's own, also
    /// where the title and the warm-up ask for it ([`Device::host`]).
    #[test]
    fn a_device_is_what_its_caps_say() {
        use crate::caps::reference;
        let pascal = Device::of(&reference::nvidia_pascal());
        let lacks = Lacks { doubles: false, barycentrics: true };
        assert_eq!(pascal, Device { min_lod_clamp: true, mesh_as_compute: true, wave64_native: false, lacks });
        let turing = Device::of(&reference::nvidia_turing());
        assert_eq!(turing, Device { min_lod_clamp: true, ..Device::default() });
        // Nothing known of the device: nothing it may lack is used.
        let unknown = Device::of(&crate::caps::Caps::unknown());
        let lacks = Lacks { doubles: true, barycentrics: true };
        assert_eq!(unknown, Device { mesh_as_compute: true, lacks, ..Device::default() });
        match crate::host::host() {
            Some(host) => assert_eq!(Device::host(), Some(Device::of(&host.caps))),
            None => assert_eq!(Device::host(), None),
        }
    }

    /// The form made for dispatches counted in threads is its own entry: it
    /// reads the counts, the other does not.
    #[test]
    fn thread_totals_are_part_of_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        let build = [7u8; 32];
        let container = b"a console container".as_slice();
        let runs = AtomicU64::new(0);
        let translate = |_: &[u8]| {
            runs.fetch_add(1, Ordering::Relaxed);
            Ok(shader())
        };
        let counted = victory_shader::emit::Options { thread_totals: true, ..opts(false, false, false) };
        assert!(!cached(&cache, &build, (opts(false, false, false), Lacks::default()), container, translate).1);
        assert!(!cached(&cache, &build, (counted, Lacks::default()), container, translate).1);
        assert!(cached(&cache, &build, (counted, Lacks::default()), container, translate).1);
        assert_eq!(runs.load(Ordering::Relaxed), 2);
    }

    /// A translation made with mesh programs as compute is its own entry:
    /// neither kind answers for the other.
    #[test]
    fn mesh_as_compute_is_part_of_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        let build = [7u8; 32];
        let container = b"a console container".as_slice();
        let runs = AtomicU64::new(0);
        let translate = |_: &[u8]| {
            runs.fetch_add(1, Ordering::Relaxed);
            Ok(shader())
        };
        assert!(!cached(&cache, &build, (opts(false, false, false), Lacks::default()), container, translate).1);
        assert!(!cached(&cache, &build, (opts(false, true, false), Lacks::default()), container, translate).1);
        assert!(!cached(&cache, &build, (opts(true, true, false), Lacks::default()), container, translate).1);
        assert!(!cached(&cache, &build, (opts(true, true, false), Lacks { doubles: true, barycentrics: false }), container, translate).1);
        assert_eq!(runs.load(Ordering::Relaxed), 4, "four keys, four translations");
        assert!(cached(&cache, &build, (opts(false, true, false), Lacks::default()), container, translate).1);
        assert!(cached(&cache, &build, (opts(false, false, false), Lacks::default()), container, translate).1);
        assert_eq!(runs.load(Ordering::Relaxed), 4);
    }

    /// A translation asking for waves of 64 is its own entry, and a host
    /// with waves of 32 keeps the keys it had.
    #[test]
    fn wave64_native_is_part_of_the_key() {
        for (flags, key) in [
            ((false, false), 0),
            ((true, false), 1),
            ((false, true), 2),
            ((true, true), 3),
        ] {
            assert_eq!(device_key(flags.0, flags.1, false), key, "unchanged for {flags:?}");
            assert_eq!(device_key(flags.0, flags.1, true), key | 4, "{flags:?}");
        }
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        let build = [7u8; 32];
        let container = b"a console container".as_slice();
        let runs = AtomicU64::new(0);
        let translate = |_: &[u8]| {
            runs.fetch_add(1, Ordering::Relaxed);
            Ok(shader())
        };
        assert!(!cached(&cache, &build, (opts(false, false, false), Lacks::default()), container, translate).1);
        assert!(!cached(&cache, &build, (opts(false, false, true), Lacks::default()), container, translate).1);
        assert!(cached(&cache, &build, (opts(false, false, true), Lacks::default()), container, translate).1);
        assert!(cached(&cache, &build, (opts(false, false, false), Lacks::default()), container, translate).1);
        assert_eq!(runs.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn translations_come_back_from_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        let build = [7u8; 32];
        let container = b"a console container".as_slice();
        let runs = AtomicU64::new(0);
        let translate = |_: &[u8]| {
            runs.fetch_add(1, Ordering::Relaxed);
            Ok(shader())
        };
        assert_eq!(
            cached(&cache, &build, (opts(false, false, false), Lacks::default()), container, translate),
            (Ok(shader()), false)
        );
        assert_eq!(
            cached(&cache, &build, (opts(false, false, false), Lacks::default()), container, translate),
            (Ok(shader()), true)
        );
        assert_eq!(runs.load(Ordering::Relaxed), 1, "the second came from disk");

        // Another build translates again.
        assert_eq!(
            cached(&cache, &[8; 32], (opts(false, false, false), Lacks::default()), container, translate).0,
            Ok(shader())
        );
        assert_eq!(runs.load(Ordering::Relaxed), 2);

        // A damaged entry is a miss, translated and stored again.
        for e in walk(dir.path()) {
            std::fs::write(e, b"VSH1 broken").unwrap();
        }
        assert_eq!(
            cached(&cache, &build, (opts(false, false, false), Lacks::default()), container, translate),
            (Ok(shader()), false)
        );
        assert_eq!(runs.load(Ordering::Relaxed), 3);
        assert_eq!(
            cached(&cache, &build, (opts(false, false, false), Lacks::default()), container, translate),
            (Ok(shader()), true)
        );
        assert_eq!(runs.load(Ordering::Relaxed), 3);

        // Refusals are stored with their reason, and not tried again.
        let fails = AtomicU64::new(0);
        let fail = |_: &[u8]| {
            fails.fetch_add(1, Ordering::Relaxed);
            Err::<HostShader, _>("unsupported".to_owned())
        };
        let refused = (Err("unsupported".to_owned()), false);
        assert_eq!(cached(&cache, &build, (opts(false, false, false), Lacks::default()), b"other", fail), refused);
        assert_eq!(cached(&cache, &build, (opts(false, false, false), Lacks::default()), b"other", fail), (refused.0, true));
        assert_eq!(fails.load(Ordering::Relaxed), 1);
    }

    /// The key's parts: a change to any of them (the translator's sources,
    /// this file's encoding, the loop limit) makes another key, so no entry
    /// written before it is read.
    #[test]
    fn the_key_covers_translator_encoding_and_settings() {
        let on = [true, false, false];
        let k = key("0123456789abcdef", b"encoding", 1 << 20, on, 2);
        assert_eq!(k, key("0123456789abcdef", b"encoding", 1 << 20, on, 2));
        assert_ne!(k, key("0123456789abcdee", b"encoding", 1 << 20, on, 2));
        assert_ne!(k, key("0123456789abcdef", b"encoding.", 1 << 20, on, 2));
        assert_ne!(k, key("0123456789abcdef", b"encoding", 1 << 19, on, 2));
        assert_ne!(k, key("0123456789abcdef", b"encoding", 1 << 20, [false, false, false], 2));
        assert_ne!(k, key("0123456789abcdef", b"encoding", 1 << 20, [true, true, true], 2));
        assert_ne!(k, key("0123456789abcdef", b"encoding", 1 << 20, on, 1));
        assert_ne!(k, key("0123456789abcdef", b"encoding", 1 << 20, on, 0));
        assert_eq!(
            *build(),
            key(
                victory_shader::SOURCE_HASH,
                ENCODING,
                victory_shader::emit::loop_limit(),
                [read_marks(), victory_shader::emit::plain_substores(), victory_shader::emit::no_lockstep()],
                victory_shader::emit::exchange_barriers()
            )
        );
        // The encoding part is this file as built.
        assert!(
            std::str::from_utf8(ENCODING)
                .unwrap()
                .contains("fn encode(translation: &Result<HostShader, String>)")
        );
    }

    fn walk(dir: &std::path::Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            if e.path().is_dir() {
                files.extend(walk(&e.path()));
            } else {
                files.push(e.path());
            }
        }
        files
    }

    #[test]
    fn entries_round_trip_and_reject_damage() {
        let bytes = encode(&Ok(shader()));
        assert_eq!(decode(&bytes), Some(Ok(shader())));
        assert_eq!(decode(&bytes[..bytes.len() - 1]), None);
        assert_eq!(decode(&[bytes.as_slice(), &[0]].concat()), None);
        assert_eq!(decode(b"VSH0"), None);
        let refusal = Err("GFX10 code at 0x10: x is not supported".to_owned());
        assert_eq!(decode(&encode(&refusal)), Some(refusal));
        assert_eq!(decode(&[b"VSHE".as_slice(), &[0xff]].concat()), None);
    }
}
