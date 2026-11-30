//! Host pipelines are made by workers, not by the title thread that first
//! records a draw with them. Translating a shader and the host driver's
//! compile take from milliseconds to seconds each (structurisation of the
//! biggest compute programs ~0.4 s, some driver compiles 3.4 s), and Grand
//! Theft Auto VI's first world frame wants over 1,200 new pipelines: made
//! on its recording threads, that frame took more than 30 s and the
//! title's GPU watchdog ended the run.
//!
//! A first use queues the pipeline and waits for it within a budget per
//! frame, so the cheap ones (menus, one-off passes such as a colour-grading
//! bake) are there at once; past the budget a draw or dispatch
//! whose pipeline is not ready is dropped, as an untranslated one is.
//! Pipelines a draw waits for go ahead of those started early (at the
//! title's creation, because an earlier run drew them).
//!
//! shortcut: the budget (half a second of waiting per title frame) is a
//! guess; a pass the title runs only once and whose pipeline takes longer
//! is lost.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::Shader;
use super::host::{GraphicsState, HostPipeline};

/// What a host pipeline is made from, and the host pipeline once made.
pub(crate) struct Pending {
    shaders: Vec<Arc<Shader>>,
    pub(crate) graphics: Option<Box<GraphicsState>>,
    queued: AtomicBool,
    /// Whether it went into the queue of pipelines a draw waits for, and
    /// whether a worker took it (it may be in both queues).
    now: AtomicBool,
    taken: AtomicBool,
    made: OnceLock<Option<HostPipeline>>,
    /// Its compute pipeline for dispatches counted in threads, made on the
    /// first one whose last group is not whole ([`counted`]).
    counted: OnceLock<Option<HostPipeline>>,
    /// What identifies it across runs (shader containers and state), and
    /// whether a draw has used it yet.
    pub(crate) key: String,
    used: AtomicBool,
}

// SAFETY: D3D12 objects are free-threaded; the graphics state (whose input
// elements point into its own names) is only read after creation.
unsafe impl Send for Pending {}
// SAFETY: as above.
unsafe impl Sync for Pending {}

impl Pending {
    pub(crate) fn new(shaders: Vec<Arc<Shader>>, graphics: Option<Box<GraphicsState>>) -> Pending {
        let key = key(&shaders, graphics.as_deref());
        #[cfg(feature = "diagnostics")]
        log("created", &key, || {
            let state = graphics.as_ref().map(|g| g.describe()).unwrap_or_default();
            format!("{shaders:?}\t{state}")
        });
        Pending {
            key,
            shaders,
            graphics,
            queued: AtomicBool::new(false),
            now: AtomicBool::new(false),
            taken: AtomicBool::new(false),
            made: OnceLock::new(),
            counted: OnceLock::new(),
            used: AtomicBool::new(false),
        }
    }

    fn make(&self) {
        self.made.get_or_init(|| {
            let (started, cpu) = (Instant::now(), super::thread_cpu());
            let made = HostPipeline::new(&self.shaders, self.graphics.as_deref());
            #[cfg(feature = "diagnostics")]
            log_built(&self.key);
            let (user, kernel) = super::thread_cpu_since(cpu);
            tracing::debug!(
                shaders = ?self.shaders,
                ms = started.elapsed().as_millis() as u64,
                user_ms = user,
                kernel_ms = kernel,
                "pipeline made"
            );
            made
        });
        let (lock, done) = &DONE;
        let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
        done.notify_all();
    }
}

/// What identifies a title pipeline across runs: its shader containers
/// and graphics state.
pub(crate) fn key(shaders: &[Arc<Shader>], graphics: Option<&GraphicsState>) -> String {
    let mut key = blake3::Hasher::new();
    for s in shaders {
        key.update(s.stage.as_bytes());
        key.update(s.hash.as_bytes());
    }
    key.update(graphics.map(|g| g.describe()).unwrap_or_default().as_bytes());
    key.finalize().to_hex()[..32].to_owned()
}

/// Why a pipeline has no host pipeline (diagnostics): its shaders that do
/// not translate, else "refused" or "being made"; `None` if it has one.
#[cfg(feature = "diagnostics")]
pub(crate) fn missing(p: &Pending) -> Option<String> {
    match p.made.get() {
        Some(Some(_)) => None,
        None => Some("being made".into()),
        Some(None) => {
            let failed: Vec<String> = p
                .shaders
                .iter()
                .filter(|s| matches!(s.translated.get(), Some(None)))
                .map(|s| format!("{} {}", s.stage, s.hash))
                .collect();
            Some(if failed.is_empty() {
                format!("refused {:?}", p.shaders)
            } else {
                format!("untranslated {}", failed.join(" + "))
            })
        }
    }
}

/// Indirect calls without a host pipeline, by (kind, root cause).
#[cfg(feature = "diagnostics")]
pub(crate) type IndirectMissing = std::collections::BTreeMap<(u32, &'static str), u64>;

/// Counts one indirect call of kind `kind` dropped for `why`, a reason
/// [`missing`] gave (or a skip).
#[cfg(feature = "diagnostics")]
pub(crate) fn count_indirect(missing: &mut IndirectMissing, kind: u32, why: &str) {
    let cause = ["refused", "untranslated", "being made", "skipped", "no pipeline set"]
        .into_iter()
        .find(|c| why.starts_with(c))
        .unwrap_or("other");
    *missing.entry((kind, cause)).or_default() += 1;
}

/// The log line for `missing` over `frames` frames, if any. Not a "dropped
/// by reason" line: its calls are in those already.
#[cfg(feature = "diagnostics")]
pub(crate) fn indirect_line(missing: &IndirectMissing, frames: f64) -> Option<String> {
    let parts: Vec<String> = missing
        .iter()
        .map(|(&(kind, cause), &n)| format!("kind {kind} {cause} {:.1}", n as f64 / frames))
        .collect();
    (!parts.is_empty()).then(|| {
        format!("indirect calls without a host pipeline, a frame (counted above too): {}", parts.join(", "))
    })
}

/// Logs the library name of the host pipeline this thread just made or
/// loaded for `key` (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn log_built(key: &str) {
    if let Some((name, loaded)) = super::library::LAST.take() {
        log("built", key, || format!("{name}\t{}", if loaded { "loaded" } else { "made" }));
    }
}

/// `VICTORY_PIPELINE_LOG=<file>` (diagnostics): a line per title pipeline
/// key created (`created`, its shaders, its state as described) and first
/// drawn or dispatched with (`used`), and its host pipeline's library name
/// once made or loaded (`built`, also from the pre-build), to compare what
/// a run creates with what the pre-build makes.
#[cfg(feature = "diagnostics")]
fn log(what: &str, key: &str, rest: impl FnOnce() -> String) {
    use std::collections::HashSet;
    use std::io::Write;
    static LOG: Mutex<Option<(std::fs::File, HashSet<String>)>> = Mutex::new(None);
    static PATH: OnceLock<Option<std::ffi::OsString>> = OnceLock::new();
    let Some(path) = PATH.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_LOG")) else {
        return;
    };
    let mut log = LOG.lock().unwrap_or_else(|e| e.into_inner());
    if log.is_none() {
        *log = std::fs::File::create(path).ok().map(|f| (f, HashSet::new()));
    }
    let Some((file, seen)) = log.as_mut() else { return };
    if seen.insert(format!("{what} {key}")) {
        let _ = writeln!(file, "{what}\t{key}\t{}", rest());
    }
}

/// Signalled whenever a worker has made a pipeline.
static DONE: (Mutex<()>, Condvar) = (Mutex::new(()), Condvar::new());

/// Waiting allowed per title frame, over all threads, unless
/// `VICTORY_PIPELINE_WAIT_MS` says otherwise.
const BUDGET: Duration = Duration::from_millis(500);

/// The budget `value` (milliseconds, from `VICTORY_PIPELINE_WAIT_MS`)
/// asks for; the default if it is unset or not a number.
fn parse_budget(value: Option<&str>) -> Duration {
    value.and_then(|v| v.trim().parse::<u64>().ok()).map_or(BUDGET, Duration::from_millis)
}

fn budget() -> Duration {
    static B: OnceLock<Duration> = OnceLock::new();
    *B.get_or_init(|| parse_budget(std::env::var("VICTORY_PIPELINE_WAIT_MS").ok().as_deref()))
}

/// Why a draw was dropped, from a reason [`missing`] gave (diagnostics):
/// 0 refused, 1 still being made, 2 other.
#[cfg(feature = "diagnostics")]
pub(crate) fn cause_of(why: &str) -> usize {
    if why.starts_with("refused") || why.starts_with("untranslated") {
        0
    } else if why == "being made" {
        1
    } else {
        2
    }
}

/// Draws dropped by cause (refused, being made, other) from per-reason
/// counts (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn by_cause(drops: &[(String, u64)]) -> [u64; 3] {
    let mut sums = [0; 3];
    for (why, n) in drops {
        sums[cause_of(why)] += n;
    }
    sums
}

/// Pipelines queued and not made yet.
static WAITING: AtomicU64 = AtomicU64::new(0);

/// Pipelines queued and not made yet (for the frame line).
pub(crate) fn waiting() -> u64 {
    WAITING.load(Ordering::Relaxed)
}

/// The host pipeline if it is made (or is made within the frame's budget);
/// queues it on first use.
pub(crate) fn ready(p: &Arc<Pending>) -> Option<&HostPipeline> {
    // Listed for an early start in later runs from its first use, made or
    // not: one a run never got made is the one it should start early.
    if !p.used.swap(true, Ordering::Relaxed) {
        super::library::note_used(&p.key);
        #[cfg(feature = "diagnostics")]
        log("used", &p.key, String::new);
    }
    if p.made.get().is_none() {
        start(p, true);
        wait(p, crate::frame::current());
    }
    p.made.get()?.as_ref()
}

/// The compute pipeline of `p` for dispatches counted in threads, made here
/// on first use: only the few programs dispatched so take it, once each.
pub(crate) fn counted(p: &Pending) -> Option<&HostPipeline> {
    p.counted
        .get_or_init(|| {
            let (started, cpu) = (Instant::now(), super::thread_cpu());
            let made = HostPipeline::counted(&p.shaders);
            let (user, kernel) = super::thread_cpu_since(cpu);
            tracing::info!(
                shaders = ?p.shaders,
                made = made.is_some(),
                ms = started.elapsed().as_millis() as u64,
                user_ms = user,
                kernel_ms = kernel,
                "pipeline for dispatches counted in threads"
            );
            made
        })
        .as_ref()
}

/// Queues `p` for the workers: once, and once more ahead of the early
/// starts if a draw waits for it (`now`) while it is still queued.
fn start(p: &Arc<Pending>, now: bool) {
    if let Some(now) = enqueue(p, now) {
        queue(p.clone(), now);
    }
}

/// Which queue `p` goes into now (true: the one draws wait for), if any.
fn enqueue(p: &Pending, now: bool) -> Option<bool> {
    let first = !p.queued.swap(true, Ordering::Relaxed);
    if first {
        PEAK.fetch_max(WAITING.fetch_add(1, Ordering::Relaxed) + 1, Ordering::Relaxed);
    }
    let ahead = now && !p.now.swap(true, Ordering::Relaxed);
    (first || ahead && !p.taken.load(Ordering::Relaxed)).then_some(ahead)
}

/// At the title's creation of a pipeline: starts it at once if an earlier
/// run drew with it (during loading, so the world's first frames find it).
pub(crate) fn early(p: &Arc<Pending>) {
    super::library::note_created(&p.key);
    if !p.shaders.is_empty() && super::library::wanted_early(&p.key) {
        super::library::EARLY.fetch_add(1, Ordering::Relaxed);
        start(p, false);
    }
}

/// Waits for `p` while frame `frame` has budget left.
fn wait(p: &Pending, frame: u64) {
    static FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
    static WAITED_US: AtomicU64 = AtomicU64::new(0);
    if FRAME.swap(frame, Ordering::Relaxed) != frame {
        WAITED_US.store(0, Ordering::Relaxed);
    }
    let left = budget().saturating_sub(Duration::from_micros(WAITED_US.load(Ordering::Relaxed)));
    let started = Instant::now();
    let (lock, done) = &DONE;
    let mut held = lock.lock().unwrap_or_else(|e| e.into_inner());
    while p.made.get().is_none() {
        let rest = left.saturating_sub(started.elapsed());
        if rest.is_zero() {
            break;
        }
        held = done.wait_timeout(held, rest).unwrap_or_else(|e| e.into_inner()).0;
    }
    WAITED_US.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
}

/// Pipelines for the workers: those draws wait for, then those started
/// early.
static QUEUES: (Mutex<[VecDeque<Arc<Pending>>; 2]>, Condvar) =
    (Mutex::new([VecDeque::new(), VecDeque::new()]), Condvar::new());

/// Hands `p` to the workers (half the logical processors, 2 to 8), started
/// on first use.
fn queue(p: Arc<Pending>, now: bool) {
    static WORKERS: OnceLock<usize> = OnceLock::new();
    let workers = *WORKERS.get_or_init(|| {
        let n = std::thread::available_parallelism().map_or(2, |n| (n.get() / 2).clamp(2, 8));
        (0..n)
            .filter(|&i| {
                let spawned = worker(i).spawn(work);
                if let Err(e) = &spawned {
                    tracing::warn!(error = %e, "no pipeline worker");
                }
                spawned.is_ok()
            })
            .count()
    });
    if workers == 0 {
        // No worker: made here instead.
        if !p.taken.swap(true, Ordering::Relaxed) {
            p.make();
            WAITING.fetch_sub(1, Ordering::Relaxed);
        }
        return;
    }
    let (lock, work) = &QUEUES;
    lock.lock().unwrap_or_else(|e| e.into_inner())[usize::from(!now)].push_back(p);
    work.notify_one();
}

/// Stack of a pipeline worker. The device compiles a pipeline on the thread
/// that asks for it, and under vkd3d-proton the DXIL to SPIR-V step of a
/// large compute program overflowed the 2 MiB Rust gives a thread (the
/// process ended with it). Reserved, not committed: up to 8 workers.
const WORKER_STACK: usize = 32 << 20;

/// The builder of pipeline worker `i`.
fn worker(i: usize) -> std::thread::Builder {
    std::thread::Builder::new().name(format!("victory-pipelines-{i}")).stack_size(WORKER_STACK)
}

/// A worker: makes queued pipelines, those draws wait for first, and saves
/// the cache when idle (first uses of pipelines made before).
/// A queue's smallest pipeline (the oldest among equals), taken out: the
/// biggest compute programs take seconds to compile and would hold up all
/// that came after them.
// shortcut: size stands in for compile time; a linear search per pick.
fn smallest(queue: &mut VecDeque<Arc<Pending>>) -> Option<Arc<Pending>> {
    let size = |p: &Pending| p.shaders.iter().map(|s| s.container.len()).sum::<usize>();
    let at = (0..queue.len()).min_by_key(|&i| (size(&queue[i]), i))?;
    queue.remove(at)
}

fn work() {
    // Below the title's own threads (loading, recording).
    // SAFETY: a plain call on our own thread.
    unsafe {
        use windows::Win32::System::Threading::*;
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
    let (lock, work) = &QUEUES;
    loop {
        let p = {
            let mut queues = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(p) = queues.iter_mut().find_map(smallest) {
                    break p;
                }
                let (held, waited) = work
                    .wait_timeout(queues, Duration::from_secs(20))
                    .unwrap_or_else(|e| e.into_inner());
                queues = held;
                if waited.timed_out() {
                    drop(queues);
                    super::library::save(false);
                    queues = lock.lock().unwrap_or_else(|e| e.into_inner());
                }
            }
        };
        if p.taken.swap(true, Ordering::Relaxed) {
            continue; // its other queue entry
        }
        p.make();
        if WAITING.fetch_sub(1, Ordering::Relaxed) == 1 {
            drained();
        } else {
            super::library::save(false);
        }
    }
}

/// The most pipelines waiting at once since the workers last ran out.
static PEAK: AtomicU64 = AtomicU64::new(0);

/// The workers ran out of work: logged after a batch of 10 or more, and
/// the cache saved (at most every 20 s).
fn drained() {
    use super::library::{EARLY, LOADED, MADE};
    if PEAK.swap(0, Ordering::Relaxed) >= 10 {
        tracing::info!(
            made = MADE.load(Ordering::Relaxed),
            loaded = LOADED.load(Ordering::Relaxed),
            started_early = EARLY.load(Ordering::Relaxed),
            "host pipelines all made"
        );
    }
    super::library::save(false);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pipeline worker has room for a deep compile: 8 MiB of frames, which
    /// overflow (and end the process) on the 2 MiB default.
    #[test]
    fn a_worker_has_room_for_a_deep_compile() {
        fn deep(depth: u32) -> u64 {
            let frame = std::hint::black_box([depth as u8; 64 << 10]);
            if depth == 0 { u64::from(frame[0]) } else { deep(depth - 1) + u64::from(frame[1]) }
        }
        let depth = 128; // 128 frames of 64 KiB
        let sum = worker(99).spawn(move || deep(depth)).unwrap().join().unwrap();
        assert_eq!(sum, (1..=128).sum::<u64>());
    }

    /// The wait budget is 500 ms unless the variable gives milliseconds.
    #[test]
    fn the_wait_budget_is_configurable() {
        assert_eq!(parse_budget(None), Duration::from_millis(500));
        assert_eq!(parse_budget(Some("x")), Duration::from_millis(500));
        assert_eq!(parse_budget(Some(" 2000 ")), Duration::from_millis(2000));
        assert_eq!(parse_budget(Some("0")), Duration::ZERO);
    }

    /// Drops are summed by cause, by draws and not by reasons.
    #[cfg(feature = "diagnostics")]
    #[test]
    fn drops_are_summed_by_cause() {
        let drops = [
            ("refused [a]".to_owned(), 5),
            ("refused [b]".to_owned(), 2),
            ("untranslated compute 01".to_owned(), 1),
            ("being made".to_owned(), 7),
            ("skipped shader 0123".to_owned(), 1),
            ("dispatch: prepare failed".to_owned(), 3),
        ];
        assert_eq!(by_cause(&drops), [8, 7, 4]);
    }

    /// Indirect calls without a host pipeline split by kind and root cause,
    /// in a line the run digest does not read as drops of its own.
    #[cfg(feature = "diagnostics")]
    #[test]
    fn indirect_calls_without_a_pipeline_are_split_by_root_cause() {
        let mut missing = IndirectMissing::new();
        for why in ["refused [compute 01]", "refused [compute 02]", "untranslated pixel 03", "being made"] {
            count_indirect(&mut missing, 2, why);
        }
        count_indirect(&mut missing, 10, "skipped shader 04");
        let line = indirect_line(&missing, 2.0).unwrap();
        assert!(line.ends_with(
            ": kind 2 being made 0.5, kind 2 refused 1.0, kind 2 untranslated 0.5, kind 10 skipped 0.5"
        ), "{line}");
        assert!(!line.contains("/frame without a host pipeline: "));
        assert_eq!(indirect_line(&IndirectMissing::new(), 2.0), None);
    }

    /// An early start is queued once; a draw waiting for it puts it ahead,
    /// once, unless a worker has taken it.
    #[test]
    fn draws_go_ahead_of_early_starts() {
        let p = Pending::new(Vec::new(), None);
        assert_eq!(enqueue(&p, false), Some(false));
        assert_eq!(enqueue(&p, false), None);
        assert_eq!(enqueue(&p, true), Some(true));
        assert_eq!(enqueue(&p, true), None);
        let q = Pending::new(Vec::new(), None);
        assert_eq!(enqueue(&q, false), Some(false));
        q.taken.store(true, Ordering::Relaxed);
        assert_eq!(enqueue(&q, true), None);
        let r = Pending::new(Vec::new(), None);
        assert_eq!(enqueue(&r, true), Some(true));
        assert_eq!(enqueue(&r, false), None);
        // Counted as waiting by `enqueue`, never handed to a worker.
        WAITING.fetch_sub(3, Ordering::Relaxed);
    }

    /// A first use queues the pipeline and, within the budget, gets the
    /// worker's answer (here: no host pipeline for no shaders).
    #[test]
    fn first_use_is_made_by_a_worker() {
        let p = Arc::new(Pending::new(Vec::new(), None));
        assert!(ready(&p).is_none());
        assert!(p.queued.load(Ordering::Relaxed));
        let started = Instant::now();
        while p.made.get().is_none() && started.elapsed() < Duration::from_secs(10) {
            std::thread::yield_now();
        }
        assert!(matches!(p.made.get(), Some(None)));
    }
}
