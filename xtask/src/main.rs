//! Repository maintenance. Run with `cargo xtask <command>`.

mod capability;
mod comments;
mod compare;
mod dumps;
mod early;
mod load;
mod machine;
mod policy;
mod preflight;
mod queue;
mod refcmp;
mod scenes;
mod report;
mod setup;
mod smoke;
mod spirv_val;
mod stacks;

use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "xtask")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Enforce the asset policy: the repository holds only small text files
    /// we wrote. Checks tracked and untracked-but-not-ignored files.
    Policy {
        /// Check only what is staged for commit (used by the pre-commit hook).
        #[arg(long)]
        staged: bool,
    },
    /// Set up a clone: git hooks, `gh`'s default repository, and the ignored
    /// files naming the title's folder and this machine's GPUs.
    Setup {
        /// The title's folder, for a `victory.toml` not made yet.
        #[arg(long)]
        game_dir: Option<PathBuf>,
    },
    /// Run a title unattended with the diagnostics build, skip its menus and
    /// judge each graphics area. On a real GPU this can reset the driver.
    Smoke(Box<smoke::Smoke>),
    /// Run a command that uses the GPU (tests) while no smoke run is on or can
    /// start: `cargo xtask alone -- cargo test -q -p victory-gpu`.
    Alone {
        /// Where it waits in the GPU queue (default `owner`).
        #[arg(long, value_enum)]
        priority: Option<queue::Priority>,
        #[arg(last = true, required = true)]
        command: Vec<std::ffi::OsString>,
    },
    /// The GPU queue: what runs and what waits and why (default), and
    /// `queue gate`: several branches against one baseline run.
    Queue(queue::Queue),
    /// Judge one smoke run against earlier runs, per world line: speed against
    /// the spread, fidelity counters; exits with an error on a regression.
    Compare(compare::Compare),
    /// What a frame's dumped render targets hold (`VICTORY_DUMP_TARGETS=1`):
    /// list them, or measure one split by another under masks.
    Dumps(dumps::Dumps),
    /// Where the title's threads were in our code at each stack dump of a run
    /// (`VICTORY_STACKS`), and a tally of the functions they ran or waited in.
    Stacks(stacks::Stacks),
    /// The Linux `spirv-val` over the native Vulkan emitter's SPIR-V: the
    /// emitter tests' modules, and with `--run` a smoke run's dumped shaders.
    SpirvVal(spirv_val::SpirvVal),
    /// Our frame against the closest picture of the real game (a reference
    /// folder outside the repository): brightness and colour per named
    /// region, and a whole-frame score.
    Refcmp(refcmp::Refcmp),
    /// Replay every scene of a library (a manifest outside the repository)
    /// through the GPU queue and judge each against its floors: load time,
    /// ms on the card, PSNR, refcmp per region. Exits non-zero below a floor.
    Scenes(scenes::Scenes),
}

fn main() -> Result<()> {
    let root = workspace_root();
    match Cli::parse().command {
        Cmd::Policy { staged } => policy::run(&root, staged),
        Cmd::Smoke(args) => smoke::run(&root, &args),
        Cmd::Alone { command, priority } => smoke::alone(&command, priority),
        Cmd::Queue(args) => queue::run(&root, &args),
        Cmd::Compare(args) => compare::run(&args),
        Cmd::Dumps(args) => dumps::run(&args),
        Cmd::Stacks(args) => stacks::run(&args),
        Cmd::SpirvVal(args) => spirv_val::run(&root, &args),
        Cmd::Refcmp(args) => refcmp::run(&args),
        Cmd::Scenes(args) => scenes::run(&args),
        Cmd::Setup { game_dir } => setup::run(&root, game_dir.as_deref()),
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives in the workspace")
        .into()
}
