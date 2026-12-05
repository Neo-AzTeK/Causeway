//! The offline batch: every shader found goes through the translator, and
//! what it cannot handle yet is tallied.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The census translates as for a device with TiledResources tier 2 or
/// better (the host plans it from `Caps`, `caps::min_lod_clamp`).
// shortcut: the census has no device; a tier 1 adapter refuses more.
const MIN_LOD_CLAMP: bool = true;

use anyhow::Result;
use victory_gpu::shader_cache::Device;
use victory_shader::emit::host::{self, Host};
use victory_shader::emit::{self, validator::Validator};
use victory_shader::structure::{self, Atom, LaneExit};
use victory_shader::{
    Container, FourCC, HwStage, NativeProgram, RootType, ShaderError, ir, native_programs,
};
use victory_shader::{io, resource};

use crate::shader::{MAX_FILE, Source, sources};

#[derive(Default)]
struct Tally {
    containers: usize,
    duplicates: usize,
    programs: usize,
    translated: usize,
    instructions: usize,
    structured: usize,
    vector: usize,
    guarded: usize,
    /// Guards that read a mask the pass cannot see into.
    opaque: usize,
    lane_branches: usize,
    uniform_branches: usize,
    tracked: usize,
    loaded: usize,
    built: usize,
    constant: usize,
    /// Descriptors and scalar accesses with a computed address term.
    dynamic: usize,
    scalar: usize,
    used: usize,
    /// Used-resource entries whose root parameter no descriptor traces
    /// to, by resource and root type.
    untraced_used: BTreeMap<String, usize>,
    /// Root parameters descriptors trace to that no used entry names.
    unlisted: usize,
    /// Vertex and pixel programs, and those whose I/O was raised.
    io_programs: usize,
    io_raised: usize,
    interpolated: usize,
    vertex_values: usize,
    /// Exports by target kind.
    exports: BTreeMap<&'static str, usize>,
    /// Exports still packed as f16 pairs after the export patch.
    compressed: usize,
    /// Vertex and pixel programs every earlier stage handled, and how far
    /// emission got with them.
    emit_programs: usize,
    emitted: usize,
    validated: usize,
    pipelines: usize,
    /// The same for compute programs.
    cs_programs: usize,
    cs_emitted: usize,
    cs_validated: usize,
    cs_pipelines: usize,
    /// Emitted compute programs requiring waves of more than 32 lanes
    /// (refused by hosts with waves of 32).
    cs_wave64: usize,
    /// Emitted compute programs written for waves of 64 that ask for no more
    /// than 32 lanes: run as two halves where `halves` allows.
    cs_halves: usize,
    /// Emitted compute programs whose form for dispatches counted in threads
    /// (`emit::Options::thread_totals`) is refused.
    cs_counted_refused: usize,
    /// Why the `cs_wave64` ones ask for waves of 64.
    wave64_why: BTreeMap<String, usize>,
    /// The same for mesh programs.
    ms_programs: usize,
    ms_emitted: usize,
    ms_validated: usize,
    ms_pipelines: usize,
    /// Emitted mesh programs made as compute: past what a host's mesh stage
    /// takes (`emit`, "Mesh shaders as compute").
    ms_compute: usize,
    /// The vertex shaders emitted mesh programs draw with as compute
    /// (`emit::mesh_vertex_shader`), made and validated.
    ms_vs: usize,
    ms_vs_validated: usize,
    /// Reason → programs stopped by it, and the first one.
    failed: BTreeMap<String, (usize, String)>,
    /// With `--list`: one line per program and outcome.
    list: bool,
    lines: Vec<String>,
    /// The containers that took longest, slowest first: they set how long
    /// the census takes once the others are done.
    slowest: Vec<(std::time::Duration, String)>,
    /// With `--pipelines`: the host pipelines that took the driver longest
    /// to create, slowest first, and the time all took. The driver's own
    /// cache answers a pipeline it compiled before at once, so a second
    /// census of unchanged programs times only its cache.
    slowest_pipelines: Vec<(std::time::Duration, String)>,
    pipeline_time: std::time::Duration,
}

/// How many of the slowest containers the census names.
const SLOWEST: usize = 8;

impl Tally {
    fn fail(&mut self, reason: String, example: impl FnOnce() -> String) {
        if self.list {
            let e = example();
            self.lines.push(format!("{e}  {reason}"));
            self.failed.entry(reason).or_insert((0, e)).0 += 1;
            return;
        }
        self.failed
            .entry(reason)
            .or_insert_with(|| (0, example()))
            .0 += 1;
    }

    /// Keeps `label` if it is among the `SLOWEST` containers so far.
    fn timed(&mut self, took: std::time::Duration, label: impl FnOnce() -> String) {
        keep_slowest(&mut self.slowest, took, label);
    }

    fn merge(&mut self, other: Tally) {
        for (took, label) in other.slowest {
            self.timed(took, || label);
        }
        for (took, label) in other.slowest_pipelines {
            keep_slowest(&mut self.slowest_pipelines, took, || label);
        }
        self.pipeline_time += other.pipeline_time;
        self.containers += other.containers;
        self.duplicates += other.duplicates;
        self.programs += other.programs;
        self.translated += other.translated;
        self.instructions += other.instructions;
        self.structured += other.structured;
        self.vector += other.vector;
        self.guarded += other.guarded;
        self.opaque += other.opaque;
        self.lane_branches += other.lane_branches;
        self.uniform_branches += other.uniform_branches;
        self.tracked += other.tracked;
        self.loaded += other.loaded;
        self.built += other.built;
        self.constant += other.constant;
        self.dynamic += other.dynamic;
        self.scalar += other.scalar;
        self.used += other.used;
        for (k, n) in other.untraced_used {
            *self.untraced_used.entry(k).or_default() += n;
        }
        self.unlisted += other.unlisted;
        self.io_programs += other.io_programs;
        self.io_raised += other.io_raised;
        self.interpolated += other.interpolated;
        self.vertex_values += other.vertex_values;
        self.compressed += other.compressed;
        self.emit_programs += other.emit_programs;
        self.emitted += other.emitted;
        self.validated += other.validated;
        self.pipelines += other.pipelines;
        self.cs_programs += other.cs_programs;
        self.cs_emitted += other.cs_emitted;
        self.cs_validated += other.cs_validated;
        self.cs_pipelines += other.cs_pipelines;
        self.cs_wave64 += other.cs_wave64;
        self.cs_halves += other.cs_halves;
        self.cs_counted_refused += other.cs_counted_refused;
        for (k, n) in other.wave64_why {
            *self.wave64_why.entry(k).or_default() += n;
        }
        self.ms_programs += other.ms_programs;
        self.ms_emitted += other.ms_emitted;
        self.ms_validated += other.ms_validated;
        self.ms_pipelines += other.ms_pipelines;
        self.ms_compute += other.ms_compute;
        self.ms_vs += other.ms_vs;
        self.ms_vs_validated += other.ms_vs_validated;
        for (k, n) in other.exports {
            *self.exports.entry(k).or_default() += n;
        }
        self.lines.extend(other.lines);
        for (reason, (n, example)) in other.failed {
            self.failed.entry(reason).or_insert((0, example)).0 += n;
        }
    }
}

/// Keeps `label` in `slowest` if it is among the `SLOWEST` so far.
fn keep_slowest(
    slowest: &mut Vec<(std::time::Duration, String)>,
    took: std::time::Duration,
    label: impl FnOnce() -> String,
) {
    if slowest.len() == SLOWEST && slowest[SLOWEST - 1].0 >= took {
        return;
    }
    slowest.push((took, label()));
    slowest.sort_by_key(|s| std::cmp::Reverse(s.0));
    slowest.truncate(SLOWEST);
}

/// Emitted shaders by label, shared between threads.
type Kept = std::sync::Arc<Mutex<Vec<(String, emit::HostShader)>>>;

/// The optional checks after emission, one set per thread.
struct Checks {
    /// Shaders named in `VICTORY_PAIRS` (`vs+ps,...`, label substrings),
    /// kept to build those pipelines after the walk.
    keep: Option<Kept>,
    validator: Option<Validator>,
    host: Option<(Host, emit::HostShader)>,
}

/// The `vs+ps,...` pairs of `VICTORY_PAIRS`. Their pipelines are made on the
/// GPU, so they need `--pipelines`: without it this command opens no GPU,
/// which `cargo xtask smoke` and `alone` judge by its command line.
fn wanted_pairs(setting: &str, pipelines: bool) -> Result<Vec<(String, String)>> {
    let pairs: Vec<(String, String)> = setting
        .split(',')
        .filter_map(|p| p.split_once('+'))
        .map(|(v, p)| (v.trim().to_owned(), p.trim().to_owned()))
        .collect();
    anyhow::ensure!(
        pipelines || pairs.is_empty(),
        "VICTORY_PAIRS makes pipelines on the GPU: pass --pipelines"
    );
    Ok(pairs)
}

pub fn run(
    paths: Vec<PathBuf>,
    validate: bool,
    pipelines: bool,
    list: bool,
    jobs: Option<usize>,
) -> Result<()> {
    // Dumped shaders and validator reports are game-derived (rule #1).
    if let Some(dir) = std::env::var_os("VICTORY_EMIT_DUMP") {
        victory_core::ensure_outside_repo(Path::new(&dir))?;
    }
    let paths = crate::default_paths(paths)?;
    let dll = validate.then(Validator::default_path).flatten();
    if validate {
        Validator::load(dll.as_deref()).map_err(anyhow::Error::msg)?;
        println!(
            "validator    {}",
            dll.as_ref()
                .map_or("dxil.dll".into(), |p| p.display().to_string())
        );
    }
    if pipelines {
        Host::new(false).map_err(anyhow::Error::msg)?;
    }
    let pairs = wanted_pairs(&std::env::var("VICTORY_PAIRS").unwrap_or_default(), pipelines)?;
    let kept = std::sync::Arc::new(Mutex::new(Vec::new()));
    let threads =
        jobs.unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()));
    let seen = Mutex::new(HashSet::new());
    let total = Mutex::new(Tally::default());
    let started = std::time::Instant::now();
    for root in &paths {
        for entry in walkdir::WalkDir::new(root)
            .into_iter()
            .filter_map(Result::ok)
        {
            if !entry.file_type().is_file() || entry.metadata().map_or(0, |m| m.len()) > MAX_FILE {
                continue;
            }
            let Ok(data) = std::fs::read(entry.path()) else {
                continue;
            };
            let jobs = sources(&data);
            let next = AtomicUsize::new(0);
            std::thread::scope(|s| {
                let workers: Vec<_> = (0..threads.min(jobs.len()))
                    .map(|_| {
                        s.spawn(|| {
                            let mut t = Tally {
                                list,
                                ..Tally::default()
                            };
                            let mut checks = Checks {
                                keep: (!pairs.is_empty()).then(|| kept.clone()),
                                validator: validate
                                    .then(|| Validator::load(dll.as_deref()).ok())
                                    .flatten(),
                                host: pipelines
                                    .then(|| Host::new(false).ok().map(|h| (h, host::stub_ps())))
                                    .flatten(),
                            };
                            // `VICTORY_TRANSLATE_TRACE=1`: each container's start and end, by
                            // thread, to name one that never ends or ends its thread.
                            let trace = std::env::var_os("VICTORY_TRANSLATE_TRACE").is_some();
                            let me = format!("{:?}", std::thread::current().id());
                            while let Some(job) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                                if trace {
                                    eprintln!("TRACE start {me} {}", job.label());
                                }
                                let one = std::time::Instant::now();
                                translate(job, entry.path(), &seen, &mut t, &mut checks);
                                t.timed(one.elapsed(), || {
                                    format!("{}{}", entry.path().display(), job.label())
                                });
                                if trace {
                                    eprintln!("TRACE end {me}");
                                }
                            }
                            lock(&total).merge(t);
                        })
                    })
                    .collect();
                report(
                    entry.path(),
                    jobs.len(),
                    "containers",
                    &next,
                    started,
                    &workers,
                    String::new,
                );
            });
        }
    }
    let t = total.into_inner().unwrap_or_else(|e| e.into_inner());
    println!(
        "containers   {} ({} duplicates skipped)",
        t.containers, t.duplicates
    );
    println!(
        "programs     {} translated of {} ({} IR instructions)",
        t.translated, t.programs, t.instructions
    );
    println!(
        "structured   {} of {} ({} vector instructions, {} guarded, {} on opaque masks; \
         branches {} per lane, {} uniform)",
        t.structured,
        t.translated,
        t.vector,
        t.guarded,
        t.opaque,
        t.lane_branches,
        t.uniform_branches
    );
    println!(
        "resources    {} of {} tracked (descriptors {} loaded, {} built, {} constant; \
         {} scalar accesses; {} with a computed term)",
        t.tracked, t.translated, t.loaded, t.built, t.constant, t.scalar, t.dynamic
    );
    println!(
        "  used-resource entries {}: {} not traced {:?}; {} traced parameters not listed",
        t.used,
        t.untraced_used.values().sum::<usize>(),
        t.untraced_used,
        t.unlisted
    );
    println!(
        "I/O          {} of {} vertex and pixel programs raised ({} interpolations, \
         {} vertex values; exports {:?}, {} still f16 pairs)",
        t.io_raised, t.io_programs, t.interpolated, t.vertex_values, t.exports, t.compressed
    );
    println!(
        "DXIL         {} emitted of {} vertex and pixel programs; {} validated, {} pipelines",
        t.emitted, t.emit_programs, t.validated, t.pipelines
    );
    println!(
        "             {} emitted of {} compute programs; {} validated, {} pipelines",
        t.cs_emitted, t.cs_programs, t.cs_validated, t.cs_pipelines
    );
    println!(
        "             {} compute programs require waves of 64 (refused by hosts with waves of 32)",
        t.cs_wave64
    );
    for (why, n) in &t.wave64_why {
        println!("               {n}: {why}");
    }
    println!(
        "             {} wave64 compute programs run on waves of 32 (two halves or fewer lanes)",
        t.cs_halves
    );
    println!(
        "             {} emitted compute programs refused in their form for dispatches counted in threads",
        t.cs_counted_refused
    );
    println!(
        "             {} emitted of {} mesh programs; {} validated, {} pipelines",
        t.ms_emitted, t.ms_programs, t.ms_validated, t.ms_pipelines
    );
    println!(
        "             {} emitted mesh programs made as compute (past what a host's mesh stage takes)",
        t.ms_compute
    );
    println!(
        "             {} vertex shaders made for mesh programs drawn as compute; {} validated",
        t.ms_vs, t.ms_vs_validated
    );
    if !pairs.is_empty() {
        let kept = lock(&kept);
        let find = |name: &str| kept.iter().find(|(l, _)| l.contains(name));
        // With `VICTORY_EMIT_DUMP`, the pairs' shaders are written as files
        // and no pipeline is made: the GPU is not touched.
        let dump = std::env::var_os("VICTORY_EMIT_DUMP");
        let host = match dump {
            Some(_) => None,
            None => Some(Host::new(false).map_err(anyhow::Error::msg)?),
        };
        for (v, p) in &pairs {
            if let Some(dir) = &dump {
                for name in [v, p] {
                    if let Some((label, shader)) = find(name) {
                        let file = Path::new(dir).join(format!("{name}.dxil"));
                        std::fs::write(&file, &shader.dxil)?;
                        println!("pair {v} + {p}: {label} -> {}", file.display());
                    } else {
                        println!("pair {v} + {p}: {name} not emitted");
                    }
                }
            }
            let Some(host) = &host else { continue };
            let made = match (find(v), find(p)) {
                (Some((_, vs)), Some((_, ps))) => if vs.stage == HwStage::Ms {
                    host.mesh_pipeline(vs, ps)
                } else {
                    host.pipeline(vs, ps)
                }
                .map(|_| "pipeline created".to_owned())
                .unwrap_or_else(|e| e),
                _ => "not emitted".to_owned(),
            };
            println!("pair {v} + {p}: {made}");
        }
    }
    for (took, label) in &t.slowest {
        println!("slowest      {:>7.1} s  {label}", took.as_secs_f64());
    }
    if pipelines {
        println!(
            "pipelines    {:.1} s creating, all threads",
            t.pipeline_time.as_secs_f64()
        );
    }
    for (took, label) in &t.slowest_pipelines {
        println!("slowest pipeline {:>7.1} s  {label}", took.as_secs_f64());
    }
    let mut lines = t.lines;
    lines.sort();
    for l in lines {
        println!("{l}");
    }
    let mut failed: Vec<_> = t.failed.into_iter().collect();
    failed.sort_by_key(|(_, (n, _))| std::cmp::Reverse(*n));
    for (reason, (n, example)) in failed {
        println!("  {n:>7}  {reason}  (e.g. {example})");
    }
    Ok(())
}

/// What the census assumes the host lacks: nothing, or with
/// `VICTORY_CENSUS_NO_BARYCENTRICS=1` the `SV_Barycentrics` a GTX 1070 has not
/// (`caps::barycentrics`), to see which programs it refuses.
fn assumed_lacks() -> victory_gpu::shader_cache::Lacks {
    victory_gpu::shader_cache::Lacks {
        barycentrics: std::env::var_os("VICTORY_CENSUS_NO_BARYCENTRICS").is_some_and(|v| v != "0"),
        ..Default::default()
    }
}

/// The device the warm-up translates for, and whether mesh programs are
/// also made as compute (the cache keys the two apart). With `pipelines`,
/// the one the title runs on (`host`), so that a run finds these
/// translations. Else no device is made (another program may be using the
/// GPU, and xtask's machine lock relies on it): one as the census assumes,
/// whose mesh programs run either way; a run on a device that differs in
/// anything translates again.
// shortcut: not the forms made for dispatches counted in threads: a run
// makes each on its first use.
fn warm_device(pipelines: bool, host: impl FnOnce() -> Option<Device>) -> (Device, bool) {
    let assumed = Device { min_lod_clamp: MIN_LOD_CLAMP, lacks: assumed_lacks(), ..Device::default() };
    match pipelines.then(host).flatten() {
        Some(device) => (device, false),
        None => (assumed, true),
    }
}

/// The warm-up (`--cache`): every distinct container found goes through
/// the shader cache `run` reads (`<cache>/shaders`), by the same code, for
/// the device [`warm_device`] says (with `pipelines` the title's). With
/// `pipelines`, then the shader pack's pipelines go into the pipeline
/// library (`prebuild`); with `early` only those the early list names, and
/// no container is translated but theirs.
pub fn warm(paths: Vec<PathBuf>, jobs: Option<usize>, pipelines: bool, early: bool) -> Result<()> {
    let paths = crate::default_paths(paths)?;
    let shaders = victory_core::Config::load()?.cache_subdir("shaders")?;
    let Some(dir) = victory_gpu::shader_cache::use_shader_cache(shaders.clone()) else {
        anyhow::bail!("no shader cache in {}", shaders.display());
    };
    let threads =
        jobs.unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()));
    // The pre-build's key listing (diagnostics) translates nothing.
    if pipelines && (early || std::env::var_os("VICTORY_PREBUILD_KEYS").is_some()) {
        return crate::prebuild::run(&paths, threads, early);
    }
    let (device, both) = warm_device(pipelines, Device::host);
    let started = std::time::Instant::now();
    let seen = Mutex::new(HashSet::new());
    // Containers already cached, translated now, refused now.
    let counts = [const { AtomicUsize::new(0) }; 3];
    for root in &paths {
        for entry in walkdir::WalkDir::new(root)
            .into_iter()
            .filter_map(Result::ok)
        {
            if !entry.file_type().is_file() || entry.metadata().map_or(0, |m| m.len()) > MAX_FILE {
                continue;
            }
            let Ok(data) = std::fs::read(entry.path()) else {
                continue;
            };
            let jobs = sources(&data);
            let next = AtomicUsize::new(0);
            std::thread::scope(|s| {
                let workers: Vec<_> = (0..threads.min(jobs.len()))
                    .map(|_| {
                        s.spawn(|| {
                            while let Some(job) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                                let Some(bytes) = job.bytes() else { continue };
                                // As the title passes it: the container's own size
                                // (a raw source runs on to the end of the file).
                                let size = bytes.get(0x18..0x1c).map_or(0, |b| {
                                    u32::from_le_bytes(b.try_into().expect("4")) as usize
                                });
                                let container = &bytes[..size.min(bytes.len())];
                                let hash = blake3::hash(container);
                                if !lock(&seen).insert(hash) {
                                    continue;
                                }
                                let one = std::time::Instant::now();
                                let (done, cached) =
                                    victory_gpu::shader_cache::host_shader(container, device, false);
                                // A mesh program also as hosts without mesh
                                // shaders make it: which one runs is the
                                // host's, except a program past what a
                                // host's mesh stage takes, which is made
                                // as compute either way (its translation
                                // says `Cs`, so it is not translated
                                // twice).
                                let mesh = both && done.as_ref().is_ok_and(|s| s.stage == HwStage::Ms);
                                let (done, cached) = if mesh {
                                    let compute = Device { mesh_as_compute: true, ..device };
                                    let (compute, also) =
                                        victory_gpu::shader_cache::host_shader(container, compute, false);
                                    (done.and(compute), cached && also)
                                } else {
                                    (done, cached)
                                };
                                let k = if cached {
                                    0
                                } else if done.is_ok() {
                                    1
                                } else {
                                    2
                                };
                                counts[k].fetch_add(1, Ordering::Relaxed);
                                tracing::debug!(
                                    hash = %&hash.to_hex()[..16],
                                    ms = one.elapsed().as_millis() as u64,
                                    cached,
                                    ok = done.is_ok(),
                                    "warm-up"
                                );
                            }
                        })
                    })
                    .collect();
                let [c, t, r] = &counts;
                report(
                    entry.path(),
                    jobs.len(),
                    "containers",
                    &next,
                    started,
                    &workers,
                    || {
                        let n = |a: &AtomicUsize| a.load(Ordering::Relaxed);
                        format!(
                            "; all files so far: {} cached, {} translated, {} refused",
                            n(c),
                            n(t),
                            n(r)
                        )
                    },
                );
            });
        }
    }
    let [cached, translated, refused] = counts.map(AtomicUsize::into_inner);
    let bytes: u64 = walkdir::WalkDir::new(&dir)
        .into_iter()
        .filter_map(Result::ok)
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum();
    println!("cache        {} ({} MB)", dir.display(), bytes >> 20);
    println!(
        "containers   {} in {:.1} s: {cached} already cached, {translated} translated, {refused} refused",
        cached + translated + refused,
        started.elapsed().as_secs_f64()
    );
    if pipelines {
        crate::prebuild::run(&paths, threads, false)?;
    }
    Ok(())
}

/// Shows on stderr how far `workers` are through `file`'s `jobs` (`next`
/// hands them out) until they finish: on a terminal one line rewritten
/// every second, else a line every 10 s; then the file's last line.
pub(crate) fn report<T>(
    file: &Path,
    jobs: usize,
    what: &str,
    next: &AtomicUsize,
    started: std::time::Instant,
    workers: &[std::thread::ScopedJoinHandle<'_, T>],
    extra: impl Fn() -> String,
) {
    use std::io::IsTerminal;
    if workers.is_empty() {
        return;
    }
    let terminal = std::io::stderr().is_terminal();
    let every = std::time::Duration::from_secs(if terminal { 1 } else { 10 });
    let line = || {
        // `next` counts jobs handed out; a worker still running holds one.
        let busy = workers.iter().filter(|w| !w.is_finished()).count();
        let taken = next.load(Ordering::Relaxed).min(jobs);
        let done = taken.saturating_sub(busy);
        format!(
            "{}: {done} of {jobs} {what} ({}%), {:.0} s{}",
            file.display(),
            done * 100 / jobs.max(1),
            started.elapsed().as_secs_f64(),
            extra()
        )
    };
    let mut shown = std::time::Instant::now();
    while !workers.iter().all(|w| w.is_finished()) {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if shown.elapsed() >= every {
            shown = std::time::Instant::now();
            if terminal {
                eprint!("\r{}", line());
            } else {
                eprintln!("{}", line());
            }
        }
    }
    eprintln!("{}{}", if terminal { "\r" } else { "" }, line());
}

fn translate(
    source: &Source,
    path: &Path,
    seen: &Mutex<HashSet<blake3::Hash>>,
    t: &mut Tally,
    checks: &mut Checks,
) {
    let example = || format!("{}{}", path.display(), source.label());
    // `VICTORY_CENSUS_NAMES=<name>[,<name>...]`: only containers whose
    // label holds one of these.
    if let Ok(names) = std::env::var("VICTORY_CENSUS_NAMES")
        && !names.is_empty()
    {
        let label = source.label();
        if !names.split(',').any(|n| label.contains(n.trim())) {
            return;
        }
    }
    let Some(bytes) = source.bytes() else {
        return t.fail("corrupt record".into(), example);
    };
    t.containers += 1;
    let Ok(container) = Container::parse(&bytes) else {
        return t.fail("no DXIL part (SM5 or older)".into(), example);
    };
    let Some(dxil) = container
        .part(FourCC::DXIL)
        .or(container.part(FourCC::ACCC))
        .map(|p| p.data)
    else {
        return t.fail("no DXIL part (SM5 or older)".into(), example);
    };
    if !lock(seen).insert(blake3::hash(dxil)) {
        t.duplicates += 1;
        return;
    }
    let programs = match native_programs(dxil) {
        Ok(p) => p,
        Err(e) => return t.fail(e.to_string(), example),
    };
    // `VICTORY_CENSUS_STAGES=Ms,Cs`: only programs of these stages.
    let stages = std::env::var("VICTORY_CENSUS_STAGES").unwrap_or_default();
    for p in programs {
        if !stages.is_empty() && !stages.split(',').any(|s| s.trim() == format!("{:?}", p.stage)) {
            continue;
        }
        t.programs += 1;
        // One line per program of waves of 64, to match its outcome by label:
        // which stages and group sizes the wave-size census is about.
        if t.list && p.wave64 {
            let group = match p.io {
                victory_shader::native::StageIo::Cs(cs) => format!(
                    " threads={} lds={}",
                    cs.threads.iter().product::<u32>(),
                    cs.lds_bytes()
                ),
                _ => String::new(),
            };
            t.lines
                .push(format!("{} {:?}  wave64-program{group}", example(), p.stage));
        }
        match victory_shader::range::build(&p.patched_code(), p.wave64, p.vgprs) {
            Ok((program, structured)) => {
                t.translated += 1;
                t.instructions += program.blocks.iter().map(|b| b.insts.len()).sum::<usize>();
                // Per-lane descriptors are traced on the per-lane form; its
                // failure is listed after the resources' and I/O's.
                let lanes = structured.as_ref().ok();
                let res = match resource::track(&program, &p.layout, p.stage, lanes) {
                    Ok(r) => {
                        tally_resources(&p, &r, t);
                        Some(r)
                    }
                    Err(ShaderError::Unsupported { offset, what }) => {
                        t.fail(format!("resources: {what}"), || {
                            format!("{} {:?} at {offset:#x}", example(), p.stage)
                        });
                        None
                    }
                    Err(e) => {
                        t.fail(e.to_string(), || format!("{} {:?}", example(), p.stage));
                        None
                    }
                };
                let graphics = matches!(p.stage, HwStage::Vs | HwStage::Ps);
                let compute = p.stage == HwStage::Cs;
                let mut raised = None;
                if graphics || compute || p.stage == HwStage::Ms {
                    t.io_programs += usize::from(graphics);
                    match io::raise(&program, &p) {
                        Ok(r) => {
                            if graphics {
                                tally_io(&r, t);
                            }
                            raised = Some(r);
                        }
                        Err(ShaderError::Unsupported { offset, what }) => t
                            .fail(format!("I/O: {what}"), || {
                                format!("{} {:?} at {offset:#x}", example(), p.stage)
                            }),
                        Err(e) => t.fail(e.to_string(), || format!("{} {:?}", example(), p.stage)),
                    }
                }
                let structured = match structured {
                    Ok(s) => {
                        tally_structured(&program, &s, t);
                        Some(s)
                    }
                    Err(e) => {
                        let reason = match e {
                            ShaderError::Unsupported { what, .. } => format!("structure: {what}"),
                            ShaderError::Isa { reason, .. } => format!("structure: {reason}"),
                            e => e.to_string(),
                        };
                        t.fail(reason, || format!("{} {:?}", example(), p.stage));
                        None
                    }
                };
                if let (Some(r), Some(i), Some(s)) = (res, raised, structured) {
                    // The container's hash as the GPU side logs it.
                    let size = bytes
                        .get(24..28)
                        .and_then(|b| b.try_into().ok())
                        .map_or(0, u32::from_le_bytes) as usize;
                    let hash = blake3::hash(bytes.get(..size).unwrap_or(&bytes)).to_hex()[..16]
                        .to_owned();
                    // In every label, so a log's hashes name a program
                    // (`VICTORY_PAIRS`).
                    let label = || format!("{} {:?} {hash}", example(), p.stage);
                    *counter(t, p.stage, 0) += 1;
                    let marks = emit::Options { view_marks: true, view_reads: true, view_reads_all: false, min_lod_clamp: MIN_LOD_CLAMP, mesh_as_compute: false, wave64_native: false, thread_totals: false, no_barycentrics: assumed_lacks().barycentrics, store_probe: None, value_probe: None };
                    match emit::emit_with(&container, &p, &program, &s, &i, &r, marks) {
                        Ok(shader) => {
                            *counter(t, p.stage, 1) += 1;
                            if p.stage == HwStage::Ms && shader.stage == HwStage::Cs {
                                t.ms_compute += 1;
                                if t.list {
                                    t.lines.push(format!("{}  made as compute", label()));
                                }
                            }
                            if p.stage == HwStage::Ms {
                                vertex_for_mesh(&bytes, t, checks, label);
                            }
                            if p.wave64
                                && p.stage == HwStage::Cs
                                && emit::required_waves(&shader.dxil)
                                    .is_none_or(|(least, _)| least <= 32)
                            {
                                t.cs_halves += 1;
                            }
                            // The form a dispatch counted in threads with a
                            // part group runs (`victory-gpu`'s `DispatchX`).
                            if p.stage == HwStage::Cs {
                                let counted = emit::Options { thread_totals: true, ..marks };
                                if let Err(e) = emit::emit_with(&container, &p, &program, &s, &i, &r, counted) {
                                    t.cs_counted_refused += 1;
                                    if t.list {
                                        t.lines.push(format!("{}  counted in threads refused: {e}", label()));
                                    }
                                }
                            }
                            if shader.stage == HwStage::Cs
                                && emit::required_waves(&shader.dxil)
                                    .is_some_and(|(least, _)| least > 32)
                            {
                                let why = shader.wave64_why.clone().unwrap_or("unnamed".into());
                                if t.list {
                                    t.lines.push(format!("{}  wave64 {hash}: {why}", label()));
                                }
                                *t.wave64_why.entry(why).or_default() += 1;
                            }
                            check(shader, p.stage, t, checks, label);
                        }
                        Err(ShaderError::Unsupported { offset, what }) => t
                            .fail(format!("emit: {what}"), || {
                                format!("{} at {offset:#x}", label())
                            }),
                        Err(e) => t.fail(format!("emit: {e}"), label),
                    }
                }
            }
            Err(e) => {
                let reason = match e {
                    ShaderError::Unsupported { what, .. } => format!("unsupported: {what}"),
                    e => e.to_string(),
                };
                t.fail(reason, || format!("{} {:?}", example(), p.stage));
            }
        }
    }
}

/// The vertex shader a mesh program made as compute draws with
/// (`emit::mesh_vertex_shader`), made for every emitted mesh program (a
/// host without mesh shaders draws each so) and validated if asked to.
fn vertex_for_mesh(
    container: &[u8],
    t: &mut Tally,
    checks: &mut Checks,
    label: impl Fn() -> String,
) {
    let mut vs = match emit::mesh_vertex_shader(container) {
        Ok(vs) => vs.shader,
        Err(e) => return t.fail(format!("mesh vertex shader: {e}"), label),
    };
    t.ms_vs += 1;
    let Some(v) = checks.validator.as_mut() else {
        return;
    };
    match v.validate(&mut vs.dxil) {
        Ok(()) => t.ms_vs_validated += 1,
        Err(text) => {
            let first = text.lines().find(|l| l.contains("error")).unwrap_or("").to_owned();
            t.fail(format!("mesh vertex shader validator: {first}"), label);
        }
    }
}

/// Validates an emitted shader if asked to, counted under the console
/// program's `stage` (a mesh program made as compute is a mesh program's).
fn check(
    mut shader: emit::HostShader,
    stage: HwStage,
    t: &mut Tally,
    checks: &mut Checks,
    label: impl Fn() -> String,
) {
    if let Some(keep) = &checks.keep {
        lock(keep).push((label(), shader.clone()));
    }
    // `VICTORY_EMIT_DUMP` with `--list`: every emitted shader as a file.
    if t.list
        && let Ok(dir) = std::env::var("VICTORY_EMIT_DUMP")
    {
        let name: String = label()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let _ = std::fs::write(
            format!("{dir}/{}.dxil", &name[name.len().saturating_sub(100)..]),
            &shader.dxil,
        );
    }
    if shader.stage == HwStage::Cs
        && emit::required_waves(&shader.dxil).is_some_and(|(least, _)| least > 32)
    {
        t.cs_wave64 += 1;
        if t.list {
            t.lines.push(format!("{}  requires waves of 64", label()));
        }
    }
    if let Some((h, stub_ps)) = &checks.host {
        let started = std::time::Instant::now();
        let made = match shader.stage {
            HwStage::Vs => h.pipeline(&shader, stub_ps).map(drop),
            HwStage::Cs if stage == HwStage::Ms => h.mesh_compute_pipeline(&shader).map(drop),
            HwStage::Cs => h.compute_pipeline(&shader).map(drop),
            HwStage::Ms => h.mesh_pipeline(&shader, stub_ps).map(drop),
            _ => host::stub_vs(&shader).and_then(|vs| h.pipeline(&vs, &shader).map(drop)),
        };
        let took = started.elapsed();
        t.pipeline_time += took;
        keep_slowest(&mut t.slowest_pipelines, took, &label);
        match made {
            Ok(()) => {
                *counter(t, stage, 3) += 1;
                if t.list {
                    t.lines.push(format!(
                        "{}  pipeline created ms={} dxil={}",
                        label(),
                        took.as_millis(),
                        shader.dxil.len()
                    ));
                }
            }
            Err(e) => t.fail(format!("pipeline: {e}"), &label),
        }
    }
    let Some(v) = checks.validator.as_mut() else {
        if t.list && checks.host.is_none() {
            t.lines.push(format!("{}  emitted", label()));
        }
        return;
    };
    match v.validate(&mut shader.dxil) {
        Ok(()) => {
            *counter(t, stage, 2) += 1;
            if t.list {
                t.lines.push(format!("{}  validated", label()));
            }
        }
        Err(text) => {
            let first = text
                .lines()
                .find(|l| l.contains("error"))
                .unwrap_or(text.lines().next().unwrap_or(""))
                .to_owned();
            if let Ok(dir) = std::env::var("VICTORY_EMIT_DUMP") {
                let n = t
                    .failed
                    .get(&format!("validator: {first}"))
                    .map_or(0, |f| f.0);
                if n < 3 {
                    let name = format!(
                        "{dir}/{}_{n}",
                        first
                            .chars()
                            .filter(char::is_ascii_alphanumeric)
                            .take(40)
                            .collect::<String>()
                    );
                    let _ = std::fs::write(format!("{name}.dxil"), &shader.dxil);
                    let _ = std::fs::write(format!("{name}.txt"), format!("{}\n{text}", label()));
                }
            }
            t.fail(format!("validator: {first}"), label);
        }
    }
}

/// Emission counts of `stage`'s kind: 0 programs, 1 emitted, 2 validated,
/// 3 pipelines.
fn counter(t: &mut Tally, stage: HwStage, k: usize) -> &mut usize {
    let [a, b, c, d] = match stage {
        HwStage::Cs => [
            &mut t.cs_programs,
            &mut t.cs_emitted,
            &mut t.cs_validated,
            &mut t.cs_pipelines,
        ],
        HwStage::Ms => [
            &mut t.ms_programs,
            &mut t.ms_emitted,
            &mut t.ms_validated,
            &mut t.ms_pipelines,
        ],
        _ => [
            &mut t.emit_programs,
            &mut t.emitted,
            &mut t.validated,
            &mut t.pipelines,
        ],
    };
    [a, b, c, d].into_iter().nth(k).expect("0 to 3")
}

fn tally_io(r: &io::Io, t: &mut Tally) {
    t.io_raised += 1;
    for (_, i) in &r.interps {
        match i {
            io::Interp::Interpolated { .. } => t.interpolated += 1,
            io::Interp::Vertex { .. } => t.vertex_values += 1,
        }
    }
    for e in &r.exports {
        let kind = match e.target {
            io::Target::Color(_) => "color",
            io::Target::Depth => "depth",
            io::Target::Null => "null",
            io::Target::Position(_) => "position",
            io::Target::Param { .. } => "param",
            io::Target::Unread => "unread param",
            io::Target::Primitive => "primitive",
            io::Target::PrimitiveParam { .. } => "primitive param",
        };
        *t.exports.entry(kind).or_default() += 1;
        t.compressed += usize::from(e.compressed);
    }
}

fn tally_resources(p: &NativeProgram, r: &resource::Resources, t: &mut Tally) {
    t.tracked += 1;
    t.scalar += r.scalar.len();
    t.dynamic += r.scalar.iter().filter(|s| s.1.dynamic.is_some()).count();
    let address = |load| r.scalar.iter().find(|s| s.0 == load).map(|s| s.1);
    let mut traced = HashSet::new();
    for leaf in r.descriptors.iter().flat_map(|d| d.source.leaves()) {
        let a = match *leaf {
            resource::Source::Loaded { load, .. } | resource::Source::Fetched { load, .. } => {
                t.loaded += 1;
                address(load)
            }
            resource::Source::Built { address, .. } => {
                t.built += 1;
                t.dynamic += usize::from(address.dynamic.is_some());
                Some(address)
            }
            resource::Source::Constant(_) => {
                t.constant += 1;
                None
            }
            // A join's edge no lane takes names nothing.
            resource::Source::Never => None,
            resource::Source::Phi { .. }
            | resource::Source::Select { .. }
            | resource::Source::Lanes { .. }
            | resource::Source::LanePhi { .. } => {
                unreachable!("leaves are no phis, selects or per-lane choices")
            }
        };
        // Heaps hold dynamic resources, which no used entry lists; code
        // tables and title memory are no root parameter.
        if let Some(a) = a
            && a.param < p.layout.len()
            && !matches!(
                p.layout[a.param].root,
                RootType::ResourceHeap | RootType::SamplerHeap
            )
        {
            traced.insert(p.layout[a.param].user_data);
        }
    }
    // Root constants are listed as a CBV, read straight from the SGPRs.
    traced.extend(
        r.params
            .iter()
            .map(|&(_, param, _)| &p.layout[param])
            .filter(|l| l.root == RootType::Constants)
            .map(|l| l.user_data),
    );
    let listed: HashSet<u8> = p.used.iter().map(|u| u.user_data).collect();
    t.used += p.used.len();
    // Immediate samplers are literals in the code: the distinct sampler
    // values (decoded) are matched against the listed entries, which do not
    // say which value is whose.
    let mut values: Vec<emit::StaticSampler> = Vec::new();
    for d in r
        .descriptors
        .iter()
        .filter(|d| d.role == resource::Role::Sampler)
    {
        for leaf in d.source.leaves() {
            if let resource::Source::Constant(words) = leaf
                && let Ok(w) = <[u32; 4]>::try_from(&words[..words.len().min(4)])
            {
                let s = emit::StaticSampler::from_words(w);
                if !values.contains(&s) {
                    values.push(s);
                }
            }
        }
    }
    // Engines often declare equal samplers at several registers, so equal
    // values may stand for several entries, but never more values than
    // entries.
    let immediate = p
        .used
        .iter()
        .filter(|u| u.root == RootType::ImmediateSampler)
        .count();
    let samplers_match = !values.is_empty() && values.len() <= immediate;
    let matched = |u: &&victory_shader::UsedResource| {
        if u.root == RootType::ImmediateSampler {
            samplers_match
        } else {
            traced.contains(&u.user_data)
        }
    };
    for u in p.used.iter().filter(|u| !matched(u)) {
        *t.untraced_used
            .entry(format!("{:?} via {:?}", u.kind, u.root))
            .or_default() += 1;
    }
    t.unlisted += traced.difference(&listed).count();
}

fn tally_structured(program: &ir::Program, s: &structure::Structured, t: &mut Tally) {
    t.structured += 1;
    for (block, guards) in program.blocks.iter().zip(&s.guards) {
        t.vector += block
            .insts
            .iter()
            .filter(|i| i.read(ir::Reg::S(ir::EXEC)).is_some())
            .count();
        for &g in guards.iter().flatten() {
            t.guarded += 1;
            let support = s.bools.support(g);
            t.opaque += usize::from(support.iter().any(|a| matches!(a, Atom::Opaque(_))));
        }
    }
    for exit in &s.exits {
        if let LaneExit::Branch { when, .. } = *exit {
            if s.bools
                .support(when)
                .iter()
                .all(|a| matches!(a, Atom::Uniform(_)))
            {
                t.uniform_branches += 1;
            } else {
                t.lane_branches += 1;
            }
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    /// The warm-up translates for the title's device only with
    /// `--pipelines`; without, it makes no device.
    #[test]
    fn only_a_warm_up_with_pipelines_asks_for_the_device() {
        use super::{Device, warm_device};
        use victory_gpu::shader_cache::Lacks;
        let lacks = Lacks { doubles: false, barycentrics: true };
        let own = Device { min_lod_clamp: false, mesh_as_compute: true, wave64_native: true, lacks };
        assert_eq!(warm_device(true, || Some(own)), (own, false));
        let assumed = Device { min_lod_clamp: true, ..Device::default() };
        assert_eq!(warm_device(true, || None), (assumed, true));
        assert_eq!(warm_device(false, || panic!("made a device")), (assumed, true));
    }

    #[test]
    fn pairs_without_pipelines_are_refused() {
        assert!(super::wanted_pairs("a+b", false).is_err());
        assert_eq!(super::wanted_pairs("a + b,c", true).unwrap(), [("a".into(), "b".into())]);
        assert!(super::wanted_pairs("", false).unwrap().is_empty());
        assert!(super::wanted_pairs("no-pair", false).unwrap().is_empty());
    }

    /// Shader dumps are game-derived, so a dump directory in the repo is refused.
    #[test]
    fn emit_dump_inside_repo_is_refused() {
        // SAFETY: no other test in this binary touches the environment.
        unsafe { std::env::set_var("VICTORY_EMIT_DUMP", env!("CARGO_MANIFEST_DIR")) };
        let missing = std::env::temp_dir().join("victory-translate-no-such-dir");
        let err = super::run(vec![missing], false, false, false, Some(1)).unwrap_err();
        // SAFETY: as above; unset so a later test's `run` is not refused.
        unsafe { std::env::remove_var("VICTORY_EMIT_DUMP") };
        assert!(
            matches!(
                err.downcast_ref(),
                Some(victory_core::PolicyError::InsideRepo { .. })
            ),
            "{err}"
        );
    }
}
