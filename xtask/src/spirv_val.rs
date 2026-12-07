//! `cargo xtask spirv-val`: the Linux `spirv-val` over the native Vulkan
//! emitter's SPIR-V, so a structurizer failure names the rule and the
//! instruction it breaks (docs/TODO/vk-checks.md).
//!
//! Always: the modules `victory-shader`'s `spirv_emit` tests emit. With
//! `--run <dir>`: a smoke run's dumps, `frames/spirv/` (modules `vk/` used,
//! and with a diagnostics build those the CFG check refused, unchecked, in
//! `rejected/`) and `frames/gfx10/` (containers, `VICTORY_DUMP_GFX10=1`),
//! translated again by this build. The work is the `check_spirv_dir`
//! example's; this step runs it.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

#[derive(clap::Args)]
pub struct SpirvVal {
    /// A smoke run's folder: check its dumped shaders too.
    #[arg(long)]
    run: Option<PathBuf>,
    /// Skip the emitter tests' modules.
    #[arg(long)]
    no_tests: bool,
    /// Write the modules the CFG check refuses (from `gfx10/` containers)
    /// here, outside the repository.
    #[arg(long)]
    out: Option<PathBuf>,
}

pub fn run(root: &Path, args: &SpirvVal) -> Result<()> {
    Command::new("spirv-val")
        .arg("--version")
        .output()
        .context("spirv-val not found (Arch: spirv-tools)")?;
    let scratch = std::env::temp_dir().join(format!("xtask-spirv-val-{}", std::process::id()));
    let mut failed = Vec::new();

    if !args.no_tests {
        let dir = scratch.join("tests");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        println!("== emitter tests (spirv_emit)");
        let status = Command::new("cargo")
            .current_dir(root)
            .args(["test", "-q", "-p", "victory-shader", "--test", "spirv_emit"])
            .env("VICTORY_SPIRV_OUT", &dir)
            .status()?;
        if !status.success() {
            failed.push("spirv_emit tests".to_owned());
        }
        if !example(root, &dir, None)? {
            failed.push("emitter test modules".to_owned());
        }
    }
    if let Some(run) = &args.run {
        if let Some(out) = &args.out {
            victory_core::ensure_outside_repo(out)?;
        }
        let mut any = false;
        for (part, out) in [("spirv", None), ("gfx10", args.out.as_deref())] {
            let dir = run.join("frames").join(part);
            if !dir.is_dir() {
                continue;
            }
            any = true;
            println!("== {}", dir.display());
            if !example(root, &dir, out)? {
                failed.push(dir.display().to_string());
            }
        }
        if !any {
            bail!(
                "{} has no frames/spirv or frames/gfx10 dumps",
                run.display()
            );
        }
    }
    let _ = std::fs::remove_dir_all(&scratch);
    if failed.is_empty() {
        println!("spirv-val: all passed");
        Ok(())
    } else {
        bail!("spirv-val failed: {}", failed.join(", "))
    }
}

/// Runs `check_spirv_dir` over `dir`; true when every module passed.
fn example(root: &Path, dir: &Path, out: Option<&Path>) -> Result<bool> {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .args([
            "run",
            "-q",
            "--release",
            "-p",
            "victory-shader",
            "--example",
            "check_spirv_dir",
            "--",
        ])
        .arg(dir);
    if let Some(out) = out {
        cmd.arg("--out").arg(out);
    }
    Ok(cmd.status()?.success())
}
