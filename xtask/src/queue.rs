//! The GPU queue: every smoke run and `xtask alone` asks for the one GPU here,
//! and runs in order (priority, then first come). `cargo xtask queue` shows who
//! runs and who waits and why, and `queue gate` checks several branches
//! against one baseline run.
//!
//! One file per request in the queue folder, named `<priority>-<time>-<pid>.entry`
//! and holding the label, when it came, when it started and why it waits. The
//! machine-wide lock file stays the exclusion itself (`smoke::one_run`), so a
//! holder of the lock from an older `xtask` is respected, and the queue only
//! orders those that know it.
// shortcut: an `xtask` from before the queue polls the lock only and can take it
// between two queued runs, when its look falls in the first request's
// `FIRST_POLL`; the queue sees it only as "the lock is held outside the queue".
// shortcut: a pid is the identity of an entry; a dead process whose id another
// process now has keeps its entry until that one ends.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand, ValueEnum};

use crate::load::{self, Need};
use crate::machine::Others;
use crate::smoke::{Patience, wait_turn};

/// Who goes first: gate passes, then the owner's runs, then experiments.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
pub enum Priority {
    Gate,
    Owner,
    Experiment,
}

impl Priority {
    fn name(self) -> &'static str {
        match self {
            Priority::Gate => "gate",
            Priority::Owner => "owner",
            Priority::Experiment => "experiment",
        }
    }

    fn from_name(name: &str) -> Option<Priority> {
        [Priority::Gate, Priority::Owner, Priority::Experiment]
            .into_iter()
            .find(|p| p.name() == name)
    }

    /// `--priority`, else `CAUSEWAY_QUEUE_PRIORITY`, else `default`.
    pub fn choose(flag: Option<Priority>, default: Priority) -> Priority {
        flag.or_else(|| {
            let var = std::env::var("CAUSEWAY_QUEUE_PRIORITY").ok()?;
            Priority::from_name(var.trim())
        })
        .unwrap_or(default)
    }
}

/// Set for the commands a ticket holder starts: they run under its ticket.
pub const HOLDER_VAR: &str = "CAUSEWAY_QUEUE_HOLDER";

/// What a request says about itself.
pub struct Ask {
    pub priority: Priority,
    pub label: String,
    /// `--quiet`: also wait for builds and tests to end.
    pub quiet: bool,
    /// The free memory a run needs before it starts (a title run: always;
    /// tests: none).
    pub memory: Option<Need>,
}

impl Ask {
    #[cfg(test)]
    pub fn plain(label: &str) -> Ask {
        Ask { priority: Priority::Experiment, label: label.to_owned(), quiet: false, memory: None }
    }
}

/// One request in the queue folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub priority: Priority,
    pub order: u128,
    pub pid: u32,
    pub label: String,
    pub enqueued: u64,
    /// Unix seconds; `None` while it waits.
    pub started: Option<u64>,
    pub waiting: String,
}

impl Entry {
    fn key(&self) -> (Priority, u128, u32) {
        (self.priority, self.order, self.pid)
    }
}

/// The queue folder that belongs to a lock file.
pub fn dir_for(lock: &Path) -> PathBuf {
    let mut name = lock.as_os_str().to_owned();
    name.push(".queue");
    PathBuf::from(name)
}

fn file_name(priority: Priority, order: u128, pid: u32) -> String {
    format!("{}-{order:040}-{pid}.entry", priority.name())
}

fn parse_name(name: &str) -> Option<(Priority, u128, u32)> {
    let stem = name.strip_suffix(".entry")?;
    let mut parts = stem.splitn(3, '-');
    let priority = Priority::from_name(parts.next()?)?;
    let order = parts.next()?.parse().ok()?;
    let pid = parts.next()?.parse().ok()?;
    Some((priority, order, pid))
}

fn unix_seconds() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn unix_nanos() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos())
}

fn write_entry(dir: &Path, e: &Entry) -> Result<PathBuf> {
    let path = dir.join(file_name(e.priority, e.order, e.pid));
    let one_line = |s: &str| s.replace(['\r', '\n'], " ");
    let started = e.started.map_or(String::new(), |s| s.to_string());
    let text = format!(
        "label={}\nenqueued={}\nstarted={started}\nwaiting={}\n",
        one_line(&e.label),
        e.enqueued,
        one_line(&e.waiting)
    );
    // Whole or not there: a reader never sees half a file.
    let part = path.with_extension("part");
    std::fs::write(&part, text).with_context(|| format!("writing {}", part.display()))?;
    std::fs::rename(&part, &path).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// Puts a request in the queue.
pub fn enqueue(dir: &Path, priority: Priority, order: u128, pid: u32, label: &str) -> Result<Entry> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let entry = Entry {
        priority,
        order,
        pid,
        label: label.to_owned(),
        enqueued: unix_seconds(),
        started: None,
        waiting: "queued".into(),
    };
    write_entry(dir, &entry)?;
    Ok(entry)
}

/// The requests, running ones first, then the waiting ones in turn.
pub fn read_entries(dir: &Path) -> Vec<Entry> {
    let Ok(read) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut all: Vec<Entry> = read
        .filter_map(|f| {
            let f = f.ok()?;
            let (priority, order, pid) = parse_name(f.file_name().to_str()?)?;
            let text = std::fs::read_to_string(f.path()).unwrap_or_default();
            let get = |key: &str| {
                text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=')).map(str::to_owned)
            };
            Some(Entry {
                priority,
                order,
                pid,
                label: get("label").unwrap_or_else(|| "?".into()),
                enqueued: get("enqueued").and_then(|v| v.parse().ok()).unwrap_or(0),
                started: get("started").and_then(|v| v.parse().ok()),
                waiting: get("waiting").unwrap_or_default(),
            })
        })
        .collect();
    all.sort_by_key(|e| (e.started.is_none(), e.key()));
    all
}

/// Removes the requests of processes that are gone; returns them.
pub fn prune(dir: &Path, alive: &dyn Fn(u32) -> bool) -> Vec<Entry> {
    let mut gone = Vec::new();
    for e in read_entries(dir) {
        if !alive(e.pid) {
            let _ = std::fs::remove_file(dir.join(file_name(e.priority, e.order, e.pid)));
            gone.push(e);
        }
    }
    gone
}

/// Whether a process with this id runs.
pub fn process_alive(pid: u32) -> bool {
    crate::machine::processes().map_or(true, |all| all.iter().any(|p| p.id == pid))
}

fn age(seconds: u64) -> String {
    if seconds >= 120 {
        format!("{} min {} s", seconds / 60, seconds % 60)
    } else {
        format!("{seconds} s")
    }
}

/// What `cargo xtask queue` prints.
pub fn status_text(entries: &[Entry], now: u64) -> String {
    let mut out = String::new();
    let running: Vec<_> = entries.iter().filter(|e| e.started.is_some()).collect();
    let waiting: Vec<_> = entries.iter().filter(|e| e.started.is_none()).collect();
    if running.is_empty() {
        out += "running: nothing\n";
    }
    for e in running {
        let for_s = now.saturating_sub(e.started.unwrap_or(now));
        out += &format!(
            "running: {} (pid {}, {}, for {})\n",
            e.label,
            e.pid,
            e.priority.name(),
            age(for_s)
        );
    }
    if waiting.is_empty() {
        out += "waiting: nobody\n";
    } else {
        out += "waiting:\n";
    }
    for (n, e) in waiting.iter().enumerate() {
        out += &format!(
            "  {}. {} (pid {}, {}, for {}): {}\n",
            n + 1,
            e.label,
            e.pid,
            e.priority.name(),
            age(now.saturating_sub(e.enqueued)),
            e.waiting
        );
    }
    out
}

/// The turn at the GPU, held until dropped; the request leaves the queue then.
pub struct Ticket {
    _lock: Option<File>,
    entry: Option<PathBuf>,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if let Some(path) = &self.entry {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Leaves the queue when dropped, unless it is kept.
struct Pending(PathBuf);

impl Drop for Pending {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// What a request depends on besides the queue.
pub struct Machine<'a> {
    pub me: u32,
    pub alive: &'a dyn Fn(u32) -> bool,
    /// Takes the machine-wide lock; fails while another holds it.
    pub grab: &'a dyn Fn() -> Result<File>,
    pub snapshot: &'a dyn Fn() -> Result<Others>,
}

/// The reason the machine is not ready for a run, if it is not.
fn not_ready(m: &Machine, ask: &Ask) -> Result<Option<String>> {
    let found = (m.snapshot)()?;
    let list = |names: &std::collections::BTreeSet<String>| {
        names.iter().map(String::as_str).collect::<Vec<_>>().join(", ")
    };
    if !found.gpu.is_empty() {
        return Ok(Some(format!("the GPU is in use: {}", list(&found.gpu))));
    }
    if ask.quiet && !found.busy.is_empty() {
        return Ok(Some(format!("--quiet: the machine is busy: {}", list(&found.busy))));
    }
    if let Some(need) = ask.memory {
        let free = load::free_memory();
        if !need.met(free) {
            let free = free.map_or(String::new(), |f| format!(" ({f})"));
            return Ok(Some(format!("not enough free memory{free}")));
        }
    }
    Ok(None)
}

/// Waits for this request's turn and for a ready machine, then takes the lock.
/// A request of a dead process is dropped (taken over, not waited on). Refuses
/// once `patience.cap` has passed, naming the reason.
pub fn take(dir: &Path, m: &Machine, ask: &Ask, patience: Patience) -> Result<Ticket> {
    // A command that a holder started runs under the holder's ticket.
    if let Some(holder) = std::env::var(HOLDER_VAR).ok().and_then(|v| v.parse::<u32>().ok()) {
        let held = read_entries(dir).iter().any(|e| e.pid == holder && e.started.is_some());
        if held && (m.alive)(holder) {
            return Ok(Ticket { _lock: None, entry: None });
        }
    }
    let mine = enqueue(dir, ask.priority, unix_nanos(), m.me, &ask.label)?;
    let path = dir.join(file_name(mine.priority, mine.order, mine.pid));
    let pending = Pending(path.clone());
    let start = std::time::Instant::now();
    let mut said = None;
    let mut written = mine.waiting.clone();
    loop {
        for gone in prune(dir, m.alive) {
            println!("queue: dropped the request of a dead process: {} (pid {})", gone.label, gone.pid);
        }
        let entries = read_entries(dir);
        let ahead: Vec<&Entry> =
            entries.iter().filter(|e| e.started.is_none() && e.key() < mine.key()).collect();
        let running = entries.iter().find(|e| e.started.is_some());
        let why = if let Some(first) = ahead.first() {
            format!("{} queued ahead, first: {} (pid {})", ahead.len(), first.label, first.pid)
        } else if let Some(r) = running {
            format!("{} runs (pid {})", r.label, r.pid)
        } else if let Some(reason) = not_ready(m, ask)? {
            reason
        } else {
            match (m.grab)() {
                Ok(file) => {
                    // A GPU process that came as the lock was taken: let go.
                    if let Some(reason) = not_ready(m, ask)? {
                        drop(file);
                        reason
                    } else {
                        let now = Entry {
                            started: Some(unix_seconds()),
                            waiting: String::new(),
                            ..mine.clone()
                        };
                        write_entry(dir, &now)?;
                        std::mem::forget(pending);
                        return Ok(Ticket { _lock: Some(file), entry: Some(path) });
                    }
                }
                Err(_) => "the lock is held outside the queue (a run of an older xtask)".into(),
            }
        };
        if why != written {
            write_entry(dir, &Entry { waiting: why.clone(), ..mine.clone() })?;
            written.clone_from(&why);
        }
        // First in line: look often, so that the lock freed by the run before
        // is taken before an `xtask` from before the queue polls for it.
        let poll = if ahead.is_empty() { patience.poll.min(FIRST_POLL) } else { patience.poll };
        wait_turn(start, &mut said, &why, Patience { poll, ..patience })?;
    }
}

/// How often the first request in line looks for its turn.
const FIRST_POLL: std::time::Duration = std::time::Duration::from_millis(100);

#[derive(Args)]
pub struct Queue {
    #[command(subcommand)]
    command: Option<Sub>,
}

#[derive(Subcommand)]
enum Sub {
    /// Who runs, for how long, and who waits for what (the default).
    Status,
    /// Several branches against ONE baseline run: builds and runs each
    /// branch like the baseline (same length), and `compare`s each with it.
    /// N branches cost N+1 runs. Holds the GPU for the whole pass.
    Gate(Gate),
}

#[derive(Args)]
struct Gate {
    /// Branches (or commits) to check.
    #[arg(required = true)]
    branches: Vec<String>,
    /// The shared baseline.
    #[arg(long, default_value = "main")]
    baseline: String,
    /// Where the runs and the temporary worktrees go (outside the repository).
    #[arg(long)]
    out_dir: PathBuf,
    /// One line for each run's `--why`.
    #[arg(long, default_value = "merge gate")]
    why: String,
    /// Each smoke makes its pipelines in its world instead of pre-building
    /// them (`smoke --prebuild`, the default here): a side whose translator
    /// differs from the seed cache's then drains them for minutes there.
    #[arg(long)]
    no_prebuild: bool,
    /// Passed to every `cargo xtask smoke` (`--exe`, `--data-from`, `--seconds`,
    /// `--console`, `--env`, `--quiet`): the same for baseline and branches.
    #[arg(last = true)]
    smoke: Vec<String>,
}

/// One command of a gate pass, run in `dir` (relative to the out folder).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub name: String,
    pub dir: Option<String>,
    pub args: Vec<String>,
}

fn run_name(reference: &str) -> String {
    reference
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
        .collect()
}

/// The commands of a gate pass: the baseline's smoke first, then each
/// branch's smoke and its `compare` against that baseline.
fn gate_plan(g: &Gate) -> Vec<Step> {
    let out = &g.out_dir;
    let run_of = |name: &str| out.join(name).display().to_string();
    let smoke = |name: &str, reference: &str| {
        let mut args: Vec<String> =
            ["xtask", "smoke", "--gate", "--out"].iter().map(|s| (*s).to_owned()).collect();
        args.push(run_of(name));
        args.extend(["--why".into(), format!("{} ({reference})", g.why)]);
        if !g.no_prebuild && !g.smoke.iter().any(|a| a == "--prebuild") {
            args.push("--prebuild".into());
        }
        args.extend(g.smoke.iter().cloned());
        Step { name: format!("smoke {reference}"), dir: Some(format!("wt-{name}")), args }
    };
    let base = format!("{}-baseline", run_name(&g.baseline));
    let mut steps = vec![smoke(&base, &g.baseline)];
    for branch in &g.branches {
        let name = run_name(branch);
        steps.push(smoke(&name, branch));
        steps.push(Step {
            name: format!("compare {branch}"),
            dir: None,
            args: ["xtask", "compare"]
                .iter()
                .map(|s| (*s).to_owned())
                .chain([run_of(&name), "--baseline".into(), run_of(&base)])
                .collect(),
        });
    }
    steps
}

fn git(args: &[&str], cwd: &Path) -> Result<()> {
    let status = Command::new("git").args(args).current_dir(cwd).status().context("running git")?;
    if !status.success() {
        bail!("git {} failed: {status}", args.join(" "));
    }
    Ok(())
}

/// Replaces the folder of `VICTORY_CACHE_DIR=<seed>` among `args` by `own`, a
/// copy of the seed (empty when the seed is missing).
fn seed_cache(args: &mut [String], own: &Path) -> Result<()> {
    let Some(at) = args.iter().position(|a| a.starts_with("VICTORY_CACHE_DIR=")) else {
        return Ok(());
    };
    let seed = PathBuf::from(&args[at]["VICTORY_CACHE_DIR=".len()..]);
    if own.exists() {
        std::fs::remove_dir_all(own)?;
    }
    std::fs::create_dir_all(own)?;
    if seed.is_dir() {
        crate::smoke::copy_dir(&seed, own)?;
    }
    args[at] = format!("VICTORY_CACHE_DIR={}", own.display());
    Ok(())
}

pub fn run(root: &Path, args: &Queue) -> Result<()> {
    let lock = crate::smoke::lock_path();
    let dir = dir_for(&lock);
    match &args.command {
        None | Some(Sub::Status) => {
            prune(&dir, &process_alive);
            print!("{}", status_text(&read_entries(&dir), unix_seconds()));
            Ok(())
        }
        Some(Sub::Gate(g)) => gate(root, g),
    }
}

fn gate(root: &Path, g: &Gate) -> Result<()> {
    victory_core::ensure_outside_repo(&g.out_dir)?;
    std::fs::create_dir_all(&g.out_dir)?;
    let out = std::path::absolute(&g.out_dir)?;
    let g = Gate {
        branches: g.branches.clone(),
        baseline: g.baseline.clone(),
        out_dir: out.clone(),
        why: g.why.clone(),
        no_prebuild: g.no_prebuild,
        smoke: g.smoke.clone(),
    };
    let label = format!("gate pass: {} against {}", g.branches.join(", "), g.baseline);
    let ask = Ask { priority: Priority::Gate, label, quiet: false, memory: Some(Need::gb(load::QUIET_COMMIT_GB, load::QUIET_RAM_GB)) };
    let ticket = crate::smoke::take_gpu_as(&ask)?;
    println!("queue: gate pass has the GPU: {} runs", gate_plan(&g).iter().filter(|s| s.args[1] == "smoke").count());
    let references: Vec<&String> = std::iter::once(&g.baseline).chain(&g.branches).collect();
    let mut trees = Vec::new();
    let mut failed = Vec::new();
    let mut notes = Vec::new();
    for reference in references {
        let name = if *reference == g.baseline {
            format!("{}-baseline", run_name(reference))
        } else {
            run_name(reference)
        };
        let tree = out.join(format!("wt-{name}"));
        match git(&["worktree", "add", "--detach", &tree.display().to_string(), reference], root) {
            Ok(()) => trees.push(tree),
            Err(e) => failed.push(format!("{reference}: {e:#}")),
        }
    }
    let holder = std::process::id().to_string();
    for step in gate_plan(&g) {
        let cwd = step.dir.as_ref().map_or_else(|| root.to_owned(), |d| out.join(d));
        if !cwd.exists() {
            failed.push(format!("{}: no worktree", step.name));
            continue;
        }
        // A smoke step's `dir` is the tree whose title it runs: that tree's
        // diagnostics build is made there, and THIS checkout's `smoke` runs it
        // (a baseline from before a flag existed has no such `smoke`).
        let mut args = step.args.clone();
        let cwd = if step.dir.is_some() {
            println!("queue: gate: build for {}", step.name);
            match crate::smoke::build(&cwd) {
                Ok(exe) => args.extend(["--exe-victory".to_owned(), exe.display().to_string()]),
                Err(e) => {
                    failed.push(format!("{}: build: {e:#}", step.name));
                    continue;
                }
            }
            // A warm pipeline cache given as `--env VICTORY_CACHE_DIR=<seed>` is
            // the seed of a copy for each run: the second run must not start
            // from what the first one compiled.
            let own = out.join(format!("cache-{}", run_name(&step.name)));
            if let Err(e) = seed_cache(&mut args, &own) {
                failed.push(format!("{}: cache: {e:#}", step.name));
                continue;
            }
            root.to_owned()
        } else {
            cwd
        };
        println!("queue: gate: {}", step.name);
        let status = Command::new("cargo")
            .args(&args)
            .current_dir(&cwd)
            .env(HOLDER_VAR, &holder)
            .status()
            .context("running cargo")?;
        if !status.success() {
            // A smoke that ran to its report but failed its own areas (a cold
            // cache fails the frame rate) is judged by `compare`, not here.
            let out = step.args.iter().position(|a| a == "--out").and_then(|i| step.args.get(i + 1));
            let reported =
                step.args[1] == "smoke" && out.is_some_and(|o| Path::new(o).join("report.json").is_file());
            if reported {
                notes.push(format!("{}: failed areas of its own (its digest says which)", step.name));
            } else {
                failed.push(format!("{}: {status}", step.name));
            }
        }
    }
    for tree in trees {
        let _ = git(&["worktree", "remove", "--force", &tree.display().to_string()], root);
    }
    drop(ticket);
    for note in &notes {
        println!("queue: gate: {note}");
    }
    if failed.is_empty() {
        println!("queue: gate pass: every branch compared against {}", g.baseline);
        Ok(())
    } else {
        bail!("gate pass failed:\n  {}", failed.join("\n  "))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::BTreeSet;
    use std::time::Duration;

    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("causeway-queue-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn patient() -> Patience {
        Patience {
            poll: Duration::from_millis(5),
            every: Duration::from_secs(60),
            cap: Duration::from_secs(30),
        }
    }

    fn idle() -> Result<Others> {
        Ok(Others::default())
    }

    #[test]
    fn priorities_go_first_then_first_come() {
        let dir = scratch("order");
        enqueue(&dir, Priority::Experiment, 1, 10, "experiment 1").unwrap();
        enqueue(&dir, Priority::Gate, 5, 11, "gate late").unwrap();
        enqueue(&dir, Priority::Owner, 2, 12, "owner").unwrap();
        enqueue(&dir, Priority::Gate, 3, 13, "gate early").unwrap();
        enqueue(&dir, Priority::Experiment, 0, 14, "experiment 0").unwrap();
        let labels: Vec<_> = read_entries(&dir).into_iter().map(|e| e.label).collect();
        assert_eq!(
            labels,
            ["gate early", "gate late", "owner", "experiment 0", "experiment 1"]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_running_request_is_listed_before_the_waiting_ones() {
        let dir = scratch("running");
        enqueue(&dir, Priority::Gate, 1, 10, "waits").unwrap();
        let mut run = enqueue(&dir, Priority::Experiment, 9, 11, "runs").unwrap();
        run.started = Some(5);
        write_entry(&dir, &run).unwrap();
        let entries = read_entries(&dir);
        assert_eq!(entries[0].label, "runs");
        assert_eq!(entries[0].started, Some(5));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_dead_process_is_dropped_and_a_live_one_kept() {
        let dir = scratch("stale");
        enqueue(&dir, Priority::Gate, 1, 10, "dead").unwrap();
        enqueue(&dir, Priority::Gate, 2, 11, "alive").unwrap();
        let gone = prune(&dir, &|pid| pid != 10);
        assert_eq!(gone.len(), 1);
        assert_eq!(gone[0].label, "dead");
        let left: Vec<_> = read_entries(&dir).into_iter().map(|e| e.label).collect();
        assert_eq!(left, ["alive"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_request_behind_a_dead_one_takes_over() {
        let dir = scratch("takeover");
        // A dead process that came first and was at the head.
        enqueue(&dir, Priority::Gate, 1, 999_999, "dead head").unwrap();
        let lock = dir.join("lock");
        let grab = || crate::smoke::one_run(&lock);
        let alive = |pid: u32| pid != 999_999;
        let m = Machine { me: 4242, alive: &alive, grab: &grab, snapshot: &idle };
        let ticket = take(&dir, &m, &Ask::plain("me"), patient()).unwrap();
        let entries = read_entries(&dir);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].label, "me");
        assert!(entries[0].started.is_some());
        drop(ticket);
        assert!(read_entries(&dir).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_lower_priority_waits_for_a_higher_one_that_came_later() {
        let dir = scratch("priority");
        let lock = dir.join("lock");
        std::fs::create_dir_all(&dir).unwrap();
        // The machine is busy until released, so both wait.
        let busy = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let spawn = |label: &'static str, priority: Priority, pid: u32| {
            let (dir, lock, busy, order) = (dir.clone(), lock.clone(), busy.clone(), order.clone());
            std::thread::spawn(move || {
                let grab = || crate::smoke::one_run(&lock);
                let alive = |_| true;
                let snapshot = || {
                    let gpu = if busy.load(std::sync::atomic::Ordering::SeqCst) {
                        BTreeSet::from(["victory.exe".to_owned()])
                    } else {
                        BTreeSet::new()
                    };
                    Ok(Others { gpu, busy: BTreeSet::new() })
                };
                let m = Machine { me: pid, alive: &alive, grab: &grab, snapshot: &snapshot };
                let ask = Ask { priority, label: label.into(), quiet: false, memory: None };
                let ticket = take(&dir, &m, &ask, patient()).unwrap();
                order.lock().unwrap().push(label);
                std::thread::sleep(Duration::from_millis(50));
                drop(ticket);
            })
        };
        let experiment = spawn("experiment", Priority::Experiment, 1);
        std::thread::sleep(Duration::from_millis(100));
        let gate = spawn("gate", Priority::Gate, 2);
        std::thread::sleep(Duration::from_millis(100));
        busy.store(false, std::sync::atomic::Ordering::SeqCst);
        experiment.join().unwrap();
        gate.join().unwrap();
        assert_eq!(*order.lock().unwrap(), ["gate", "experiment"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_reason_a_request_waits_is_written_for_status() {
        let dir = scratch("reason");
        let lock = dir.join("lock");
        std::fs::create_dir_all(&dir).unwrap();
        let looks = Cell::new(0);
        let seen = std::cell::RefCell::new(String::new());
        let snapshot = || {
            looks.set(looks.get() + 1);
            if looks.get() == 3 {
                // The first two looks found the GPU in use: the file says so.
                *seen.borrow_mut() = read_entries(&dir)[0].waiting.clone();
            }
            let gpu = if looks.get() <= 2 {
                BTreeSet::from(["victory_gpu-abc.exe".to_owned()])
            } else {
                BTreeSet::new()
            };
            Ok(Others { gpu, busy: BTreeSet::new() })
        };
        let grab = || crate::smoke::one_run(&lock);
        let alive = |_| true;
        let m = Machine { me: 77, alive: &alive, grab: &grab, snapshot: &snapshot };
        drop(take(&dir, &m, &Ask::plain("probe"), patient()).unwrap());
        assert_eq!(*seen.borrow(), "the GPU is in use: victory_gpu-abc.exe");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn status_shows_what_runs_for_how_long_and_what_waits() {
        let entries = vec![
            Entry {
                priority: Priority::Experiment,
                order: 1,
                pid: 10,
                label: "smoke: fog".into(),
                enqueued: 100,
                started: Some(200),
                waiting: String::new(),
            },
            Entry {
                priority: Priority::Gate,
                order: 2,
                pid: 11,
                label: "gate pass: a, b against main".into(),
                enqueued: 150,
                started: None,
                waiting: "smoke: fog runs (pid 10)".into(),
            },
        ];
        let text = status_text(&entries, 500);
        assert!(text.contains("running: smoke: fog (pid 10, experiment, for 5 min 0 s)"), "{text}");
        assert!(text.contains("1. gate pass: a, b against main (pid 11, gate, for 5 min 50 s): smoke: fog runs (pid 10)"), "{text}");
        assert_eq!(status_text(&[], 0), "running: nothing\nwaiting: nobody\n");
    }

    #[test]
    fn a_lock_held_outside_the_queue_is_waited_for_and_named() {
        let dir = scratch("outside");
        std::fs::create_dir_all(&dir).unwrap();
        let lock = dir.join("lock");
        let held = crate::smoke::one_run(&lock).unwrap();
        let grab = || crate::smoke::one_run(&lock);
        let alive = |_| true;
        let m = Machine { me: 5, alive: &alive, grab: &grab, snapshot: &idle };
        let short = Patience { cap: Duration::from_millis(60), ..patient() };
        let err = take(&dir, &m, &Ask::plain("late"), short).err().unwrap().to_string();
        assert!(err.contains("outside the queue") && err.contains("refused"), "{err}");
        // A refused request does not stay in the queue.
        assert!(read_entries(&dir).is_empty());
        drop(held);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_gate_pass_runs_the_baseline_once_and_compares_each_branch_with_it() {
        let g = Gate {
            branches: vec!["fix/a".into(), "fix/b".into()],
            baseline: "main".into(),
            out_dir: PathBuf::from("out"),
            why: "merge gate".into(),
            no_prebuild: false,
            smoke: vec!["--seconds".into(), "300".into()],
        };
        let plan = gate_plan(&g);
        let names: Vec<_> = plan.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            ["smoke main", "smoke fix/a", "compare fix/a", "smoke fix/b", "compare fix/b"]
        );
        assert_eq!(plan.iter().filter(|s| s.args[1] == "smoke").count(), 3, "N + 1 runs");
        let compare = &plan[2];
        assert!(compare.args.iter().any(|a| a.ends_with("main-baseline")), "{compare:?}");
        assert!(plan[1].args.contains(&"300".to_owned()), "same length for every run");
    }

    #[test]
    fn every_side_of_a_gate_pass_pre_builds_or_none() {
        let gate = |no_prebuild, smoke: &[&str]| Gate {
            branches: vec!["fix/a".into()],
            baseline: "main".into(),
            out_dir: PathBuf::from("out"),
            why: "merge gate".into(),
            no_prebuild,
            smoke: smoke.iter().map(|s| (*s).to_owned()).collect(),
        };
        let prebuilds = |g: &Gate| -> Vec<usize> {
            gate_plan(g)
                .iter()
                .filter(|s| s.args[1] == "smoke")
                .map(|s| s.args.iter().filter(|a| *a == "--prebuild").count())
                .collect()
        };
        assert_eq!(prebuilds(&gate(false, &[])), [1, 1], "by default");
        assert_eq!(prebuilds(&gate(false, &["--prebuild"])), [1, 1], "given once, not twice");
        assert_eq!(prebuilds(&gate(true, &[])), [0, 0]);
    }

    #[test]
    fn a_command_of_a_ticket_holder_runs_under_its_ticket() {
        let dir = scratch("holder");
        let mut e = enqueue(&dir, Priority::Gate, 1, 31, "holder").unwrap();
        e.started = Some(1);
        write_entry(&dir, &e).unwrap();
        let grab = || -> Result<File> { bail!("must not be asked") };
        let alive = |_| true;
        let m = Machine { me: 32, alive: &alive, grab: &grab, snapshot: &idle };
        // SAFETY: tests of this module do not read this variable otherwise.
        unsafe { std::env::set_var(HOLDER_VAR, "31") };
        let ticket = take(&dir, &m, &Ask::plain("child"), patient());
        // SAFETY: as above.
        unsafe { std::env::remove_var(HOLDER_VAR) };
        assert!(ticket.is_ok());
        assert_eq!(read_entries(&dir).len(), 1, "no second request");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn each_gate_run_gets_a_copy_of_the_cache_seed() {
        let dir = scratch("cache-seed");
        let seed = dir.join("seed");
        std::fs::create_dir_all(seed.join("pipelines")).unwrap();
        std::fs::write(seed.join("pipelines").join("a.bin"), b"warm").unwrap();
        let mut args: Vec<String> = ["--exe", "x", "--env", &format!("VICTORY_CACHE_DIR={}", seed.display())]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let own = dir.join("own");
        seed_cache(&mut args, &own).unwrap();
        assert_eq!(args[3], format!("VICTORY_CACHE_DIR={}", own.display()));
        assert_eq!(std::fs::read(own.join("pipelines").join("a.bin")).unwrap(), b"warm");
        // Nothing to replace: left alone.
        let mut plain = vec!["--exe".to_owned(), "x".to_owned()];
        seed_cache(&mut plain, &dir.join("none")).unwrap();
        assert_eq!(plain, ["--exe", "x"]);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
