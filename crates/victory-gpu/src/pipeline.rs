//! Pipeline states. Both descriptions start as on PC: the root signature,
//! then the shader stages (five for graphics, one for compute); streams
//! carry the rest of the graphics state as subobjects of the standard
//! types.
//!
//! Host pipelines are made on a pipeline's first draw, not at creation (or at
//! creation if an earlier run drew with it, see [`make`]):
//! The title creates some 60,000 pipelines in its first 20
//! seconds and draws with a few dozen. Shader
//! containers are shared by content hash and translated once, on first
//! use.
//!
//! shortcut: stream pipelines with only vertex, mesh and pixel stages, and
//! compute pipelines, get host pipelines (`host` refuses other stages); the plain
//! graphics description keeps its containers only. The 32-byte
//! packet after the header stays zero: titles only copy it inline, which
//! our null command-list limits keep from running.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::HashMap;
use std::mem::offset_of;
use std::sync::{Arc, Mutex, OnceLock};

use crate::object::{self, E_INVALIDARG, HRESULT, Iid, Object, PIPELINE, Table, This, guid};
use crate::resource::PAGEABLE_IIDS;

const PIPELINE_IIDS: [Iid; 4] = [
    guid(
        0x765a30f3,
        0xf624,
        0x4c6f,
        [0xa8, 0x28, 0xac, 0xe9, 0x48, 0x62, 0x24, 0x45],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
pub(crate) struct Bytecode {
    code: *const u8,
    size: usize,
}

#[repr(C)]
pub(crate) struct GraphicsHead {
    root: This,
    /// Vertex, pixel, domain, hull, geometry.
    stages: [Bytecode; 5],
}

#[repr(C)]
pub(crate) struct ComputeHead {
    root: This,
    stage: Bytecode,
}

/// A shader container a title passed, shared by every pipeline with the
/// same bytes.
pub(crate) struct Shader {
    pub(crate) stage: &'static str,
    /// The first 8 bytes of its BLAKE3, as logged.
    pub(crate) hash: String,
    pub(crate) container_hash: [u8; 32],
    container: Vec<u8>,
    #[cfg(windows)]
    translated: OnceLock<Option<Translated>>,
    /// A compute program's form for dispatches counted in threads, made on
    /// the first such dispatch that needs it (`crate::list`'s `DispatchX`).
    #[cfg(windows)]
    counted: OnceLock<Option<Translated>>,
    /// Direct SPIR-V 1.5 translation (`PhysicalStorageBuffer64`) for native
    /// Vulkan compute dispatch when `BackendKind::VulkanNative` is active.
    #[cfg(windows)]
    spirv: OnceLock<Option<victory_shader::emit::spirv::SpirvShader>>,
}

impl std::fmt::Debug for Shader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.stage, self.hash)
    }
}

/// Every container seen, by full content hash.
static SHADERS: Mutex<Option<HashMap<[u8; 32], Arc<Shader>>>> = Mutex::new(None);

/// The shared container for `bytes`.
fn shader(stage: &'static str, bytes: &[u8]) -> Arc<Shader> {
    let full = blake3::hash(bytes);
    let mut shaders = SHADERS.lock().unwrap_or_else(|e| e.into_inner());
    shaders
        .get_or_insert_with(HashMap::new)
        .entry(*full.as_bytes())
        .or_insert_with(|| Arc::new(Shader::new(stage, bytes)))
        .clone()
}

impl Shader {
    fn new(stage: &'static str, bytes: &[u8]) -> Shader {
        let full = blake3::hash(bytes);
        let hash = full.to_hex()[..16].to_owned();
        if std::env::var_os("VICTORY_DUMP_GFX10").as_deref() == Some(std::ffi::OsStr::new("1"))
            && let Some(dir) = std::env::var_os("VICTORY_CAPTURE")
        {
            let gfx_dir = std::path::PathBuf::from(dir).join("gfx10");
            let path = gfx_dir.join(format!("{stage}_{hash}.bin"));
            if !path.exists() {
                let _ = std::fs::create_dir_all(&gfx_dir);
                let _ = std::fs::write(&path, bytes);
            }
        }
        Shader {
            stage,
            hash,
            container_hash: *full.as_bytes(),
            container: bytes.to_vec(),
            #[cfg(windows)]
            translated: OnceLock::new(),
            #[cfg(windows)]
            counted: OnceLock::new(),
            #[cfg(windows)]
            spirv: OnceLock::new(),
        }
    }
}

/// A translated shader and the console resources its code reads.
#[cfg(windows)]
pub(crate) struct Translated {
    pub(crate) host: victory_shader::emit::HostShader,
    pub(crate) used: Vec<victory_shader::UsedResource>,
    /// The vertex shader's input signature (`StageIo::Vs` inputs), empty for
    /// non-vertex stages; used to assign SPIR-V `Location`s by semantic.
    pub(crate) vs_inputs: Vec<victory_shader::native::VsInput>,
}

#[cfg(windows)]
impl Shader {
    /// The translation, made on first use (or taken from the cache); a
    /// shader that does not translate is logged once.
    pub(crate) fn translated(&self) -> Option<&Translated> {
        self.translated
            .get_or_init(|| {
                #[cfg(feature = "diagnostics")]
                self.dump();
                self.translate(false)
            })
            .as_ref()
    }

    /// The container's `ISG1` input semantics: (semantic name, semantic
    /// index, signature row), empty when it has none; the row is the SPIR-V
    /// `Location` a native pipeline binds that semantic at.
    pub(crate) fn vs_input_semantics(&self) -> Vec<(String, u32, u32)> {
        victory_shader::emit::vs_input_semantics(&self.container).unwrap_or_default()
    }

    /// Direct SPIR-V 1.5 translation (`PhysicalStorageBuffer64`), made lazily
    /// for compute, vertex, and pixel shaders when native Vulkan is active.
    pub(crate) fn spirv(&self) -> Option<&victory_shader::emit::spirv::SpirvShader> {
        self.spirv
            .get_or_init(|| {
                let res = match self.stage {
                    "compute" => victory_shader::emit::translate_compute_spirv(&self.container),
                    "vertex" => victory_shader::emit::translate_vertex_spirv(&self.container),
                    "pixel" => victory_shader::emit::translate_pixel_spirv(&self.container),
                    "mesh" => victory_shader::emit::translate_mesh_spirv(&self.container),
                    _ => return None,
                };
                match res {
                    Ok(spv) => Some(spv),
                    Err(e) => {
                        tracing::warn!(stage = self.stage, hash = %self.hash, error = %e, "SPIR-V translation unsupported");
                        #[cfg(feature = "diagnostics")]
                        self.dump_rejected_spirv(&e);
                        None
                    }
                }
            })
            .as_ref()
    }

    /// With `VICTORY_CAPTURE`: a module the emitter's CFG check refused,
    /// emitted again without it, as `spirv/rejected/<stage>_<hash>.spv`, for
    /// `cargo xtask spirv-val` to name the rule it breaks. Never run.
    #[cfg(feature = "diagnostics")]
    fn dump_rejected_spirv(&self, e: &victory_shader::ShaderError) {
        let Some(dir) = std::env::var_os("VICTORY_CAPTURE") else {
            return;
        };
        if !e.to_string().contains("unstructured SPIR-V CFG") {
            return;
        }
        let stage = match self.stage {
            "compute" => victory_shader::HwStage::Cs,
            "vertex" => victory_shader::HwStage::Vs,
            "pixel" => victory_shader::HwStage::Ps,
            "mesh" => victory_shader::HwStage::Ms,
            _ => return,
        };
        let Ok(spv) = victory_shader::emit::translate_spirv(&self.container, stage, false) else {
            return;
        };
        let dir = std::path::PathBuf::from(dir).join("spirv").join("rejected");
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join(format!("{}_{}.spv", self.stage, self.hash)), spv.as_bytes());
    }

    /// The translation for dispatches counted in threads
    /// (`victory_shader::emit::Options::thread_totals`), made on first use.
    pub(crate) fn counted(&self) -> Option<&Translated> {
        self.counted.get_or_init(|| self.translate(true)).as_ref()
    }

    fn translate(&self, thread_totals: bool) -> Option<Translated> {
        // probe: names the shader a thread overflowing its stack was on.
        #[cfg(feature = "diagnostics")]
        tracing::info!(
            stage = self.stage,
            hash = %self.hash,
            thread_totals,
            thread = std::thread::current().name().unwrap_or("?"),
            "PROBE translating"
        );
        let (started, cpu) = (std::time::Instant::now(), thread_cpu());
        let (done, cached) = translate(&self.container, thread_totals);
        let ms = started.elapsed().as_millis() as u64;
        let (user_ms, kernel_ms) = thread_cpu_since(cpu);
        #[cfg(feature = "diagnostics")]
        if let Ok(t) = &done {
            self.dump_dxil(&t.host.dxil);
        }
        match &done {
            Ok(t) => tracing::info!(
                stage = self.stage,
                hash = %self.hash,
                user_data = t.host.user_data.len(),
                samplers = t.host.samplers.len(),
                thread_totals,
                cached,
                ms,
                user_ms,
                kernel_ms,
                "shader translated"
            ),
            Err(e) => tracing::warn!(
                stage = self.stage,
                hash = %self.hash,
                error = %e,
                thread_totals,
                cached,
                ms,
                user_ms,
                kernel_ms,
                "shader does not translate; its pipelines' draws are dropped"
            ),
        }
        done.ok()
    }
}

#[cfg(all(windows, feature = "diagnostics"))]
impl Shader {
    /// With `VICTORY_DUMP_SHADERS=<dir>`: the program's root layout, used
    /// resources and decoded instructions as `<hash>.txt` there, and the
    /// console container as `<hash>.cdxil` (a replay's `--retranslate` and
    /// `sim` take it from a capture's `containers/`: programs the title
    /// makes at run time are in none of its files), for the hashes in
    /// `VICTORY_DUMP_HASHES` (comma list; all when unset). Derived from the
    /// title: keep the folder outside the repository.
    fn dump(&self) {
        use std::fmt::Write as _;
        let Some(dir) = self.dump_dir() else {
            return;
        };
        let _ = std::fs::write(dir.join(format!("{}.cdxil", self.hash)), &self.container);
        let Some(program) = victory_shader::Container::parse(&self.container)
            .ok()
            .and_then(|c| {
                let part = c.part(victory_shader::FourCC::DXIL)?;
                victory_shader::native_programs(part.data).ok()
            })
            .and_then(|all| all.into_iter().next())
        else {
            return;
        };
        let mut text = format!("{:?} wave64={} vgprs={}\n", program.stage, program.wave64, program.vgprs);
        for p in &program.layout {
            let _ = writeln!(text, "  {p:?}");
        }
        for u in &program.used {
            let _ = writeln!(text, "  {u:?}");
        }
        match victory_shader::gfx10::decode(&program.code) {
            Ok(list) => {
                let lines: Vec<(usize, String)> = list.iter().map(|i| (i.offset, i.text(program.wave64))).collect();
                for (offset, line) in &lines {
                    let _ = writeln!(text, "{offset:5x}: {line}");
                }
                text.push_str(&loops(&lines));
            }
            Err(e) => {
                let _ = writeln!(text, "undecodable: {e}");
            }
        }
        let _ = std::fs::write(dir.join(format!("{}.txt", self.hash)), text);
    }

    /// With [`Shader::dump`]'s variables: the translated DXIL container as
    /// `<hash>.dxil` (`dxc -dumpbin` disassembles it).
    fn dump_dxil(&self, dxil: &[u8]) {
        if let Some(dir) = self.dump_dir() {
            let _ = std::fs::write(dir.join(format!("{}.dxil", self.hash)), dxil);
        }
    }

    /// The folder this shader's dumps go to, if it is dumped.
    fn dump_dir(&self) -> Option<std::path::PathBuf> {
        let dir = std::env::var_os("VICTORY_DUMP_SHADERS")?;
        if let Ok(only) = std::env::var("VICTORY_DUMP_HASHES")
            && !only.split(',').any(|h| h.trim() == self.hash)
        {
            return None;
        }
        Some(dir.into())
    }
}

/// The loops of a decoded program (`offset`, text), for its dump: each
/// backward branch, the instructions from its target to it, and the image
/// and scalar loads among them, so that a loop whose exit hangs on what it
/// loads stands out (docs/debugging.md, "Reading a GPU hang").
#[cfg(all(windows, feature = "diagnostics"))]
fn loops(lines: &[(usize, String)]) -> String {
    use std::fmt::Write as _;
    let mut text = String::from("loops:
");
    for (at, line) in lines {
        let Some(target) = line
            .split_whitespace()
            .skip_while(|w| !w.starts_with("s_branch") && !w.starts_with("s_cbranch"))
            .find_map(|w| w.strip_prefix("label_"))
            .and_then(|l| usize::from_str_radix(l, 16).ok())
        else {
            continue;
        };
        if target > *at {
            continue;
        }
        let body: Vec<&String> = lines.iter().filter(|(o, _)| (target..=*at).contains(o)).map(|(_, l)| l).collect();
        let images = body.iter().filter(|l| l.starts_with("image_")).count();
        let loads = body.iter().filter(|l| l.starts_with("s_load") || l.starts_with("s_buffer_load") || l.starts_with("buffer_load")).count();
        let branch = line.split_whitespace().next().unwrap_or("");
        let _ = writeln!(text, "  {target:x}..{at:x}: {} instructions, {images} image, {loads} loads, {branch}", body.len());
    }
    text
}

#[cfg(all(test, windows, feature = "diagnostics"))]
mod loop_tests {
    /// Backward branches are loops, with their image and scalar loads;
    /// forward ones are not.
    #[test]
    fn a_dump_lists_its_loops() {
        let lines: Vec<(usize, String)> = [
            (0x10, "s_mov_b32 s0, 0"),
            (0x14, "s_buffer_load_dword s1, s[4:7], s0"),
            (0x1c, "image_sample_lz v[4:7], v[8:9], s[8:15], s[44:47] dmask:0xf dim:SQ_RSRC_IMG_2D"),
            (0x24, "s_cbranch_scc1 label_0030"),
            (0x28, "s_cbranch_scc0 label_0014"),
            (0x30, "s_endpgm"),
        ]
        .into_iter()
        .map(|(o, l)| (o, l.to_string()))
        .collect();
        assert_eq!(super::loops(&lines), "loops:
  14..28: 4 instructions, 1 image, 1 loads, s_cbranch_scc0
");
    }
}

/// This thread's processor time so far, user and kernel, in 100 ns units.
#[cfg(windows)]
fn thread_cpu() -> (u64, u64) {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
    let mut t = [FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 }; 4];
    let [created, exited, kernel, user] = &mut t;
    // SAFETY: four times of our own thread into our own variables.
    unsafe { GetThreadTimes(GetCurrentThread(), created, exited, kernel, user) };
    let v = |f: &FILETIME| u64::from(f.dwHighDateTime) << 32 | u64::from(f.dwLowDateTime);
    (v(user), v(kernel))
}

/// This thread's processor time since `then` ([`thread_cpu`]): user and
/// kernel milliseconds. Against the wall time, it tells work from waiting
/// (for a processor, a lock, the disk).
#[cfg(windows)]
fn thread_cpu_since(then: (u64, u64)) -> (u64, u64) {
    let now = thread_cpu();
    ((now.0 - then.0) / 10_000, (now.1 - then.1) / 10_000)
}

/// The translation, and whether it came from the cache.
#[cfg(windows)]
fn translate(container: &[u8], thread_totals: bool) -> (Result<Translated, String>, bool) {
    let device = crate::shader_cache::Device::host().unwrap_or_default();
    let (host, cached) = crate::shader_cache::host_shader(container, device, thread_totals);
    (host.and_then(|host| with_resources(container, host)), cached)
}

#[cfg(windows)]
fn with_resources(
    container: &[u8],
    host: victory_shader::emit::HostShader,
) -> Result<Translated, String> {
    use victory_shader::{Container, FourCC, HwStage};
    let c = Container::parse(container).map_err(|e| e.to_string())?;
    let used = match c.part(FourCC::DXIL).or(c.part(FourCC::ACCC)) {
        Some(part) => victory_shader::native_programs(part.data)
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|p| {
                matches!(
                    p.stage,
                    HwStage::Vs | HwStage::Ps | HwStage::Ms | HwStage::Cs
                )
            })
            .map(|p| {
                let vs_inputs = match &p.io {
                    victory_shader::StageIo::Vs { inputs, .. } => inputs.clone(),
                    _ => Vec::new(),
                };
                (p.used, vs_inputs)
            })
            .unwrap_or_default(),
        None => Default::default(),
    };
    let (used, vs_inputs) = used;
    Ok(Translated { host, used, vs_inputs })
}

#[repr(C)]
struct Pipeline {
    object: Object,
    packet: [u32; 8],
    /// Each used stage's container.
    shaders: Vec<Arc<Shader>>,
    /// Whether a list has bound it yet (its shaders are logged then).
    bound: std::sync::atomic::AtomicBool,
    /// What its host pipeline is made from, and the host pipeline once made
    /// (by a worker: the title may release the pipeline meanwhile).
    #[cfg(windows)]
    host: Arc<make::Pending>,
}
const _: () = assert!(offset_of!(Pipeline, packet) == 0x10);

/// Stage names, in description order.
const GRAPHICS_STAGES: [&str; 5] = ["vertex", "pixel", "domain", "hull", "geometry"];

fn pipeline<'a>(this: This) -> &'a Pipeline {
    // SAFETY: the title passes one of our pipelines.
    unsafe { &*this.cast::<Pipeline>() }
}

/// List method: logs each pipeline's shaders the first time a list binds
/// it, so a run lists the shaders its frames need first.
pub(crate) fn bound(this: This) {
    if this.is_null() {
        return;
    }
    let p = pipeline(this);
    if p.bound.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let frame = crate::frame::current();
    for shader in &p.shaders {
        tracing::info!(pipeline = ?this, frame, stage = shader.stage, size = shader.container.len(), hash = %shader.hash, "first bind");
    }
}

/// The host pipeline of a title pipeline; `None` if one of its shaders does
/// not translate, the host refuses it, or it is still being made (its first
/// use starts that, see [`make`]).
#[cfg(windows)]
pub(crate) fn host_pipeline<'a>(this: This) -> Option<&'a host::HostPipeline> {
    if this.is_null() {
        return None;
    }
    make::ready(&pipeline(this).host)
}

/// The compute pipeline of a title pipeline for dispatches counted in
/// threads whose last group is not whole (`list`'s `DispatchX`); `None`
/// where it does not translate or the host refuses it.
#[cfg(windows)]
pub(crate) fn counted_pipeline<'a>(this: This) -> Option<&'a host::HostPipeline> {
    if this.is_null() {
        return None;
    }
    make::counted(&pipeline(this).host)
}

/// Host pipelines queued and not made yet.
#[cfg(windows)]
pub(crate) fn making() -> u64 {
    make::waiting()
}

/// Draws and dispatches dropped since the last [`take_drops`], by reason
/// (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
static DROPS: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

/// Shader hashes as printed in the pipeline diagnostics.
#[cfg(all(windows, feature = "diagnostics"))]
fn parse_skip_hashes(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|hash| !hash.is_empty())
        .filter_map(|hash| {
            if hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                Some(hash.to_ascii_lowercase())
            } else {
                tracing::warn!(
                    hash,
                    "VICTORY_SKIP_PIPELINES expects 16-digit shader hashes"
                );
                None
            }
        })
        .collect()
}

#[cfg(all(windows, feature = "diagnostics"))]
fn skipped_shader(p: &Pipeline) -> Option<&str> {
    first_listed(skip_hashes(), &p.shaders)
}

/// The hashes of `VICTORY_SKIP_PIPELINES`, read once.
#[cfg(all(windows, feature = "diagnostics"))]
fn skip_hashes() -> &'static [String] {
    static HASHES: OnceLock<Vec<String>> = OnceLock::new();
    HASHES.get_or_init(|| {
        let value = std::env::var("VICTORY_SKIP_PIPELINES").unwrap_or_default();
        parse_skip_hashes(&value)
    })
}

/// The first of `shaders` whose hash `hashes` lists.
#[cfg(all(windows, feature = "diagnostics"))]
fn first_listed<'a>(hashes: &[String], shaders: &'a [Arc<Shader>]) -> Option<&'a str> {
    if hashes.is_empty() {
        return None;
    }
    shaders.iter().find(|shader| hashes.contains(&shader.hash)).map(|shader| shader.hash.as_str())
}

/// Whether `VICTORY_SKIP_PIPELINES` lists one of `shaders`: such a pipeline
/// is never made either (`make::start`), so the device never compiles it
/// (one large compute program's compile recursed without end in
/// vkd3d-proton, `docs/TODO/series-s-picture.md`).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn skips_any(shaders: &[Arc<Shader>]) -> bool {
    first_listed(skip_hashes(), shaders).is_some()
}

#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn is_skipped(this: This) -> bool {
    if this.is_null() {
        return false;
    }
    let p = pipeline(this);
    let skipped = skipped_shader(p).is_some();
    // With `VICTORY_DUMP_SHADERS`, a skipped pipeline's programs are still
    // translated, so dumped: making the pipeline is what fails, not this.
    if skipped && std::env::var_os("VICTORY_DUMP_SHADERS").is_some() {
        for s in &p.shaders {
            let _ = s.translated();
        }
    }
    skipped
}

/// The shaders of `this`, as host pipelines are named (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn shaders_of(this: This) -> String {
    if this.is_null() {
        return "no pipeline".into();
    }
    format!("{:?}", pipeline(this).shaders)
}

/// The compute shader of `this` with its translation, if one is made already:
/// also for a pipeline the host refused. Never translates (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn compute_translation<'a>(this: This) -> Option<(&'a str, &'a Translated)> {
    if this.is_null() {
        return None;
    }
    let shader = pipeline(this).shaders.iter().find(|s| s.stage == "compute")?;
    Some((&shader.hash, shader.translated.get()?.as_ref()?))
}

/// Counts a draw or dispatch of `this` intentionally skipped or dropped
/// for want of a host pipeline (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn note_drop(this: This) {
    if let Some(why) = drop_reason(this) {
        note_waited(this, &why);
        note_why(why);
    }
}

/// The pipelines draws dropped as still being made waited for since the
/// last [`take_waited`], by identity (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
static WAITED: Mutex<Option<std::collections::HashSet<usize>>> = Mutex::new(None);

/// Notes the pipeline a drop for `why` waited for, if it is still being
/// made (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
fn note_waited(this: This, why: &str) {
    if make::cause_of(why) == 1 && !this.is_null() {
        let id = Arc::as_ptr(&pipeline(this).host) as usize;
        WAITED.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(id);
    }
}

/// How many pipelines the draws dropped as still being made waited for
/// since the last call (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn take_waited() -> usize {
    WAITED.lock().unwrap_or_else(|e| e.into_inner()).take().map_or(0, |w| w.len())
}

/// [`note_drop`] for an indirect call of kind `kind`: counted once among the
/// drops, and by kind and root cause for [`indirect_missing_line`].
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn note_indirect_drop(kind: u32, this: This) {
    if let Some(why) = drop_reason(this) {
        let mut missing = INDIRECT_MISSING.lock().unwrap_or_else(|e| e.into_inner());
        make::count_indirect(&mut missing, kind, &why);
        note_waited(this, &why);
        note_why(why);
    }
}

/// The log line splitting by kind and root cause the indirect calls without
/// a host pipeline since the last one (also counted in [`take_drops`]).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn indirect_missing_line(frames: f64) -> Option<String> {
    let missing = std::mem::take(&mut *INDIRECT_MISSING.lock().unwrap_or_else(|e| e.into_inner()));
    make::indirect_line(&missing, frames)
}
#[cfg(all(windows, feature = "diagnostics"))]
static INDIRECT_MISSING: Mutex<make::IndirectMissing> = Mutex::new(std::collections::BTreeMap::new());

/// Why a draw or dispatch of `this` has no host pipeline to run on; `None`
/// if it has one after all.
#[cfg(all(windows, feature = "diagnostics"))]
fn drop_reason(this: This) -> Option<String> {
    if this.is_null() {
        return Some("no pipeline set".to_owned());
    }
    let p = pipeline(this);
    skipped_shader(p)
        .map(|hash| format!("skipped shader {hash}"))
        .or_else(|| make::missing(&p.host))
}

/// Counts a draw or dispatch dropped for `why` (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn note_why(why: String) {
    if make::cause_of(&why) == 0 {
        crate::replay::when::refused(&why);
    }
    let mut drops = DROPS.lock().unwrap_or_else(|e| e.into_inner());
    *drops.get_or_insert_with(HashMap::new).entry(why).or_default() += 1;
}

/// Draws dropped by cause (refused, being made, other) in `drops`
/// (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn drops_by_cause(drops: &[(String, u64)]) -> [u64; 3] {
    make::by_cause(drops)
}

/// The drops counted since the last call, most first (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn take_drops() -> Vec<(String, u64)> {
    let drops = DROPS.lock().unwrap_or_else(|e| e.into_inner()).take();
    let mut drops: Vec<(String, u64)> = drops.into_iter().flatten().collect();
    // Frame reports only show the first 40 reasons. Keep ties ordered so
    // a HashMap iteration order change cannot change which reasons appear.
    drops.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    drops
}

/// The stage's container, if it has one.
fn copy(stage: &'static str, code: &Bytecode) -> Option<Arc<Shader>> {
    // SAFETY: the title passes `size` bytes of shader code.
    code_of(code).map(|bytes| shader(stage, unsafe { &*bytes }))
}

/// The bytes a stage's bytecode names, if any.
fn code_of(code: &Bytecode) -> Option<*const [u8]> {
    (!code.code.is_null() && code.size != 0)
        .then(|| std::ptr::slice_from_raw_parts(code.code, code.size))
}

fn hand_out(
    shaders: Vec<Arc<Shader>>,
    #[cfg(windows)] graphics: Option<Box<host::GraphicsState>>,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    tracing::trace!(?shaders, "pipeline state");
    #[cfg(windows)]
    let host = Arc::new(make::Pending::new(shaders.clone(), graphics));
    #[cfg(windows)]
    make::early(&host);
    let pipeline = Box::new(Pipeline {
        object: Object::new(&FUNCTIONS),
        packet: [0; 8],
        #[cfg(windows)]
        host,
        shaders,
        bound: std::sync::atomic::AtomicBool::new(false),
    });
    object::hand_out(PIPELINE, pipeline, iid, &PIPELINE_IIDS, out)
}

/// Device method.
pub(crate) extern "system" fn create_graphics(
    _: This,
    desc: *const GraphicsHead,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let stages = GRAPHICS_STAGES.iter().zip(&desc.stages);
    let shaders = stages.filter_map(|(s, c)| copy(s, c)).collect();
    hand_out(
        shaders,
        #[cfg(windows)]
        None,
        iid,
        out,
    )
}

/// Device method.
pub(crate) extern "system" fn create_compute(
    _: This,
    desc: *const ComputeHead,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    #[cfg(all(windows, feature = "diagnostics"))]
    // SAFETY: the title passes `size` bytes of shader code.
    deserialize::probe::created_compute(code_of(&desc.stage).map(|c| unsafe { &*c }));
    hand_out(
        copy("compute", &desc.stage).into_iter().collect(),
        #[cfg(windows)]
        None,
        iid,
        out,
    )
}

/// Device method 0x1f0: the plain compute description plus console
/// extensions `(desc, extension count, extensions, iid, out)`.
/// shortcut: the extensions (console shader settings) are ignored, as is
/// the rest of the description.
pub(crate) extern "system" fn create_compute_x(
    this: This,
    desc: *const ComputeHead,
    _extensions: u32,
    _extended: *const u8,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    create_compute(this, desc, iid, out)
}

/// A pipeline described as a stream: its size and the subobjects, each a
/// type then its data, padded to 8 bytes.
#[repr(C)]
pub(crate) struct StreamDesc {
    size: usize,
    stream: *const u8,
}

/// A subobject type's size (type included), and the stage it is if it is a
/// shader. The console numbers amplification and mesh shaders 23 and 24
/// (PC: 24 and 25); its own types from 25 on are not sized yet.
fn subobject(kind: u32) -> Option<(usize, Option<&'static str>)> {
    let stage = |name| Some((24, Some(name)));
    match kind {
        1 => stage("vertex"),
        2 => stage("pixel"),
        3 => stage("domain"),
        4 => stage("hull"),
        5 => stage("geometry"),
        6 => stage("compute"),
        23 => stage("amplification"),
        24 => stage("mesh"),
        0 => Some((16, None)),
        12 | 19 => Some((24, None)),
        7 | 15 => Some((40, None)),
        8 => Some((336, None)),
        10 => Some((48, None)),
        11 => Some((56, None)),
        17 => Some((16, None)),
        21 => Some((64, None)),
        22 => Some((32, None)),
        9 | 13 | 14 | 16 | 18 | 20 => Some((8, None)),
        _ => None,
    }
}

/// Device method: a pipeline from a stream; the shaders are kept, and the
/// graphics state for the host pipeline.
pub(crate) extern "system" fn create_stream(
    _: This,
    desc: *const StreamDesc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if desc.stream.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the title passes a whole stream.
    let stream = unsafe { std::slice::from_raw_parts(desc.stream, desc.size) };
    #[allow(unused_variables)]
    let (shaders, graphics) = read_stream(stream, copy);
    hand_out(
        shaders,
        #[cfg(windows)]
        Some(Box::new(graphics)),
        iid,
        out,
    )
}

#[cfg(windows)]
type Graphics = host::GraphicsState;
#[cfg(not(windows))]
type Graphics = ();

/// A stream's shaders (each made by `shader` from its stage and bytecode)
/// and graphics state. Its pointers (shader code, input elements) must be
/// valid: the title's own, or the pre-build's.
fn read_stream(
    stream: &[u8],
    shader: impl Fn(&'static str, &Bytecode) -> Option<Arc<Shader>>,
) -> (Vec<Arc<Shader>>, Graphics) {
    let mut shaders = Vec::new();
    #[allow(unused_mut, clippy::let_unit_value)]
    let mut graphics = Graphics::default();
    let mut at = 0;
    while at + 8 <= stream.len() {
        let kind = u32::from_le_bytes(stream[at..at + 4].try_into().expect("4 bytes"));
        let Some((size, stage)) = subobject(kind) else {
            tracing::warn!(
                kind,
                at,
                "pipeline subobject of unknown size; the rest is ignored"
            );
            break;
        };
        if at + size > stream.len() {
            break;
        }
        if let Some(stage) = stage {
            // SAFETY: a shader subobject has its bytecode at +8.
            let code = unsafe { &*stream.as_ptr().add(at + 8).cast::<Bytecode>() };
            shaders.extend(shader(stage, code));
        }
        #[cfg(windows)]
        // SAFETY: a whole subobject of this kind lies at `at`.
        unsafe {
            graphics.read(kind, stream.as_ptr().add(at))
        };
        at += size;
    }
    (shaders, graphics)
}

extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &PIPELINE_IIDS).then_some(this);
    object::answer(PIPELINE, iid, found, out)
}
extern "system" fn release(this: This) -> u32 {
    object::release_boxed::<Pipeline>(this)
}

/// IUnknown 3, object 4, device child 1, pipeline 3.
static FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<PIPELINE, 24>());
    f[0] = query as *const ();
    f[2] = release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    Table(f)
};

#[cfg(windows)]
mod fallback;
#[cfg(windows)]
pub use fallback::counts as fallback_counts;
#[cfg(windows)]
pub(crate) use fallback::drew as fallback_drew;
pub(crate) mod deserialize;
pub(crate) mod host;
#[cfg(windows)]
mod library;
#[cfg(windows)]
mod make;
#[cfg(windows)]
pub(crate) mod samplers;

/// Host pipelines made and loaded from the library since start (the
/// memory census).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn host_counts() -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (library::MADE.load(Relaxed), library::LOADED.load(Relaxed))
}

/// Keeps compiled host pipelines, and the list of title pipelines to start
/// early, in `dir` (a folder of the cache) across runs.
#[cfg(windows)]
pub fn use_pipeline_cache(dir: std::path::PathBuf) {
    library::use_pipeline_cache(dir);
}

/// Saves the pipeline cache now if anything was added (at the end of a run).
#[cfg(windows)]
pub fn save_pipeline_cache() {
    library::save(true);
}

/// The pre-build: a title pipeline made ahead of a run into the pipeline
/// library (`use_pipeline_cache`), by the code a run makes it with, so the
/// run finds it there under the same name.
#[cfg(windows)]
pub struct Prebuild {
    shaders: Vec<Arc<Shader>>,
    graphics: Option<Box<host::GraphicsState>>,
}

// SAFETY: as `make::Pending`: the graphics state's input elements point
// into its own names, and it is only read.
#[cfg(windows)]
unsafe impl Send for Prebuild {}

#[cfg(windows)]
impl Prebuild {
    /// The pipeline a creation stream describes, as the title passes it to
    /// the device.
    ///
    /// # Safety
    /// The stream's pointers point at live shader code and input elements.
    pub unsafe fn graphics(stream: &[u8]) -> Prebuild {
        // Shaders of their own: a pre-build must not keep every container.
        let own = |stage, code: &Bytecode| {
            // SAFETY: the caller's pointers.
            code_of(code).map(|b| Arc::new(Shader::new(stage, unsafe { &*b })))
        };
        let (shaders, graphics) = read_stream(stream, own);
        Prebuild {
            shaders,
            graphics: Some(Box::new(graphics)),
        }
    }

    /// The compute pipeline of a container.
    pub fn compute(container: &[u8]) -> Prebuild {
        Prebuild {
            shaders: vec![Arc::new(Shader::new("compute", container))],
            graphics: None,
        }
    }

    /// What a run lists the pipeline by (its early list).
    pub fn key(&self) -> String {
        make::key(&self.shaders, self.graphics.as_deref())
    }

    /// Its shaders and state as a diagnostics build logs them.
    pub fn describe(&self) -> String {
        let state = self.graphics.as_ref().map(|g| g.describe()).unwrap_or_default();
        format!("{:?}\t{state}", self.shaders)
    }

    /// Makes the host pipeline, or finds it in the library; why not if it
    /// gets none.
    pub fn make(&self) -> Result<(), String> {
        let key = self.key();
        library::keep_early_list();
        // Without the run's log lines per shader and pipeline: tens of
        // thousands of them would bury the pre-build's own report.
        let quiet = tracing::Dispatch::none();
        let made = tracing::dispatcher::with_default(&quiet, || {
            host::HostPipeline::new(&self.shaders, self.graphics.as_deref())
        });
        #[cfg(feature = "diagnostics")]
        make::log_built(&key);
        if made.is_some() {
            // shortcut: a pipeline the library refused to store is listed
            // too; a run then makes it at first use.
            library::note_prebuilt(key);
        }
        library::save(false);
        match made {
            Some(_) => Ok(()),
            None => Err(match self.shaders.iter().find(|s| s.translated().is_none()) {
                Some(s) => format!("{} shader does not translate", s.stage),
                None => "the host refuses it".into(),
            }),
        }
    }
}

/// Host pipelines made, and loaded from the library, since the start.
#[cfg(windows)]
pub fn pipeline_counts() -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (library::MADE.load(Relaxed), library::LOADED.load(Relaxed))
}

/// Whether a pre-build has put the title pipeline `key` in the library
/// (a second pre-build skips it without translating or loading anything).
#[cfg(windows)]
pub fn prebuilt(key: &str) -> bool {
    library::prebuilt(key)
}

/// Whether an earlier run drew or dispatched with the title pipeline `key`.
#[cfg(windows)]
pub fn wanted_early(key: &str) -> bool {
    library::wanted_early(key)
}

#[cfg(test)]
mod tests {
    #[cfg(all(windows, feature = "diagnostics"))]
    #[test]
    fn skip_hashes_accepts_full_hashes_only() {
        assert!(super::parse_skip_hashes(" , ").is_empty());
        assert_eq!(
            super::parse_skip_hashes(" 0123456789ABCDEF, 0123456789abcde, xyz, 0011223344556677,"),
            ["0123456789abcdef", "0011223344556677"]
        );
    }

    /// A pipeline is skipped, and so never made, when one of its shaders is
    /// listed; none is when the list is empty.
    #[cfg(all(windows, feature = "diagnostics"))]
    #[test]
    fn a_listed_shader_skips_its_pipeline() {
        let (a, b) = (super::Shader::new("compute", b"one"), super::Shader::new("pixel", b"two"));
        let shaders = [std::sync::Arc::new(a), std::sync::Arc::new(b)];
        let b_hash = shaders[1].hash.clone();
        assert_eq!(super::first_listed(&[], &shaders), None);
        assert_eq!(super::first_listed(&["0000000000000000".into()], &shaders), None);
        assert_eq!(super::first_listed(std::slice::from_ref(&b_hash), &shaders), Some(b_hash.as_str()));
    }

    use super::*;
    use crate::object::{S_OK, slot};

    fn shaders(p: This) -> Vec<(&'static str, Vec<u8>)> {
        pipeline(p)
            .shaders
            .iter()
            .map(|s| (s.stage, s.container.clone()))
            .collect()
    }

    #[test]
    fn pipelines_keep_their_shaders() {
        let (vs, ps) = ([1u8, 2, 3], [4u8; 5]);
        let none = || Bytecode {
            code: std::ptr::null(),
            size: 0,
        };
        let desc = GraphicsHead {
            root: std::ptr::null(),
            stages: [
                Bytecode {
                    code: vs.as_ptr(),
                    size: vs.len(),
                },
                Bytecode {
                    code: ps.as_ptr(),
                    size: ps.len(),
                },
                none(),
                none(),
                none(),
            ],
        };
        let mut p = std::ptr::null();
        assert_eq!(
            create_graphics(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut p),
            S_OK
        );
        assert_eq!(
            shaders(p),
            [("vertex", vs.to_vec()), ("pixel", ps.to_vec())]
        );
        // A second pipeline with the same pixel shader shares its container.
        let mut q = std::ptr::null();
        create_graphics(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut q);
        assert!(Arc::ptr_eq(
            &pipeline(p).shaders[1],
            &pipeline(q).shaders[1]
        ));
        assert_eq!(slot::<extern "system" fn(This) -> u32>(p, 0x10)(p), 0);
    }

    /// The stream layout the title builds (title+0x86f090): root
    /// signature, five shader slots (the first a mesh shader), blend, sample
    /// mask, rasterizer, depth-stencil 1, sample description, input layout,
    /// topology, render target and depth formats: 0x2b0 bytes.
    #[test]
    fn streams_yield_their_shaders() {
        let (ms, ps) = ([9u8; 7], [4u8; 5]);
        let mut stream = vec![0u8; 0x2b0];
        let mut put = |at: usize, v: u64| stream[at..at + 8].copy_from_slice(&v.to_le_bytes());
        for (at, kind) in [
            (0x10, 24),
            (0x28, 2),
            (0x40, 3),
            (0x58, 4),
            (0x70, 5),
            (0x88, 8),
            (0x1d8, 9),
            (0x1e0, 10),
            (0x210, 21),
            (0x250, 17),
            (0x260, 12),
            (0x278, 14),
            (0x280, 15),
            (0x2a8, 16),
        ] {
            put(at, kind);
        }
        put(0x18, ms.as_ptr() as u64);
        put(0x20, ms.len() as u64);
        put(0x30, ps.as_ptr() as u64);
        put(0x38, ps.len() as u64);
        // Topology type 3 (triangles), one render target of format 28.
        put(0x278, 14 | 3 << 32);
        put(0x280, 15 | 28 << 32);
        put(0x2a0, 1 << 32);
        let desc = StreamDesc {
            size: stream.len(),
            stream: stream.as_ptr(),
        };
        let mut p = std::ptr::null();
        let hr = create_stream(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut p);
        assert_eq!(hr, S_OK);
        assert_eq!(shaders(p), [("mesh", ms.to_vec()), ("pixel", ps.to_vec())]);
        #[cfg(windows)]
        {
            let g = pipeline(p).host.graphics.as_deref().unwrap();
            assert_eq!(g.topology.0, 3);
            assert_eq!(
                (g.targets.NumRenderTargets, g.targets.RTFormats[0].0),
                (1, 28)
            );
        }
    }

    /// The pre-build reads a stream as the title's creation does: the same
    /// shaders and state, so the same key and the same host pipeline name.
    #[cfg(windows)]
    #[test]
    fn a_prebuild_is_the_pipeline_the_title_creates() {
        let (vs, ps) = ([7u8; 9], [5u8; 6]);
        let name = c"TEXCOORD";
        // One input element: name, index 2, format 16, slot 1, offset 8.
        let mut element = [0u8; 32];
        element[..8].copy_from_slice(&(name.as_ptr() as u64).to_le_bytes());
        for (i, w) in [2u32, 16, 1, 8, 0, 0].iter().enumerate() {
            element[8 + 4 * i..12 + 4 * i].copy_from_slice(&w.to_le_bytes());
        }
        let mut stream = vec![0u8; 0x2b0];
        let put = |s: &mut Vec<u8>, at: usize, v: u64| {
            s[at..at + 8].copy_from_slice(&v.to_le_bytes())
        };
        let kinds = [(0x10, 1), (0x28, 2), (0x40, 3), (0x58, 4), (0x70, 5), (0x88, 8)];
        for (at, kind) in kinds.into_iter().chain([(0x210, 21), (0x250, 17)]) {
            put(&mut stream, at, kind);
        }
        put(&mut stream, 0x18, vs.as_ptr() as u64);
        put(&mut stream, 0x20, vs.len() as u64);
        put(&mut stream, 0x30, ps.as_ptr() as u64);
        put(&mut stream, 0x38, ps.len() as u64);
        put(&mut stream, 0x8c, 1 << 32); // independent blend
        put(&mut stream, 0x1d8, 9 | 0xffff_ffff << 32);
        put(&mut stream, 0x1e0, 10 | 3 << 32); // solid fill
        put(&mut stream, 0x254, 1);
        put(&mut stream, 0x260, 12);
        put(&mut stream, 0x268, element.as_ptr() as u64);
        put(&mut stream, 0x270, 1);
        put(&mut stream, 0x278, 14 | 4 << 32);
        put(&mut stream, 0x280, 15 | 87 << 32);
        put(&mut stream, 0x2a0, 1 << 32);
        put(&mut stream, 0x2a8, 16 | 40 << 32);
        let desc = StreamDesc {
            size: stream.len(),
            stream: stream.as_ptr(),
        };
        let mut p = std::ptr::null();
        assert_eq!(create_stream(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut p), S_OK);
        // SAFETY: the stream points at live code and elements.
        let pre = unsafe { Prebuild::graphics(&stream) };
        let title = pipeline(p);
        assert_eq!(pre.key(), title.host.key);
        let state = title.host.graphics.as_deref().unwrap().describe();
        assert!(state.contains(r#"\"TEXCOORD\" 2 16 1 8 0 0"#), "{state}");
        assert_eq!(pre.describe(), format!("{:?}\t{state}", title.shaders));
        // Another state is another pipeline.
        put(&mut stream, 0x1e0, 10 | 2 << 32);
        // SAFETY: as above.
        assert_ne!(unsafe { Prebuild::graphics(&stream) }.key(), title.host.key);
    }
}
