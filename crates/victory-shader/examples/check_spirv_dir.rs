//! `spirv-val` over SPIR-V modules and over the native Vulkan emitter's
//! translation of dumped containers (`cargo xtask spirv-val` runs it).
//!
//! `check_spirv_dir <dir|file> [--out <dir>] [--dis]`, `<dir>` searched
//! recursively:
//! - `*.spv`: validated as they are (a run's `spirv/` dumps, the emitter
//!   tests' modules);
//! - `<stage>_<hash>.bin` (containers a run dumped with `VICTORY_DUMP_GFX10=1`):
//!   translated as `vk/` does; a module the in-process CFG check refuses is
//!   emitted again without it and validated, so `spirv-val` names the rule
//!   it breaks. `--out` writes those modules there, and the emitted ones
//!   `spirv-val` refuses as `*.invalid.spv` (outside the repository).
//!
//! One file and `--dis`: also prints the disassembly.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use victory_shader::HwStage;

fn validate_spirv(bytes: &[u8]) -> Result<(), String> {
    let mut child = Command::new("spirv-val")
        .args(["--target-env", "vulkan1.3", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn spirv-val: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(bytes);
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("wait spirv-val: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
    }
}

/// The rule a `spirv-val` message names, without ids: groups failures.
fn rule(msg: &str) -> String {
    let first = msg.lines().next().unwrap_or("");
    let first = first
        .strip_prefix("error: line ")
        .map_or(first, |r| r.split_once(": ").map_or(r, |x| x.1));
    first
        .split_whitespace()
        .map(|w| {
            if w.chars().any(|c| c.is_ascii_digit()) {
                "#"
            } else {
                w
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn stage_of(name: &str) -> Option<HwStage> {
    [
        ("compute_", HwStage::Cs),
        ("vertex_", HwStage::Vs),
        ("pixel_", HwStage::Ps),
        ("mesh_", HwStage::Ms),
    ]
    .into_iter()
    .find(|(p, _)| name.starts_with(p))
    .map(|(_, s)| s)
}

fn files(root: &Path, out: &mut Vec<PathBuf>) {
    if root.is_file() {
        out.push(root.to_owned());
        return;
    }
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            files(&p, out);
        } else if p.extension().is_some_and(|e| e == "spv" || e == "bin") {
            out.push(p);
        }
    }
}

#[derive(Default)]
struct Tally {
    modules: usize,
    valid: usize,
    containers: usize,
    emitted: usize,
    rejected: usize,
    rejected_valid: usize,
    /// Translation errors other than the CFG check: reason -> (count, example).
    unsupported: BTreeMap<String, (usize, String)>,
    /// spirv-val failures: (kind, rule) -> (count, example file: message).
    invalid: BTreeMap<(&'static str, String), (usize, String)>,
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut root = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut dis = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--out" => out_dir = args.next().map(PathBuf::from),
            "--dis" => dis = true,
            _ => root = Some(PathBuf::from(a)),
        }
    }
    let root = root.expect("usage: check_spirv_dir <dir|file> [--out <dir>] [--dis]");
    if let Some(d) = &out_dir {
        std::fs::create_dir_all(d).expect("create --out");
    }
    let mut entries = Vec::new();
    files(&root, &mut entries);
    entries.sort();

    let total = Mutex::new(Tally::default());
    let next = std::sync::atomic::AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(8, |n| n.get());
    std::thread::scope(|s| {
        for _ in 0..threads.min(entries.len().max(1)) {
            s.spawn(|| {
                let mut t = Tally::default();
                while let Some(path) =
                    entries.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                {
                    check(path, out_dir.as_deref(), &mut t, dis && entries.len() == 1);
                }
                let mut all = total.lock().unwrap();
                all.modules += t.modules;
                all.valid += t.valid;
                all.containers += t.containers;
                all.emitted += t.emitted;
                all.rejected += t.rejected;
                all.rejected_valid += t.rejected_valid;
                for (k, (n, ex)) in t.unsupported {
                    all.unsupported.entry(k).or_insert((0, ex)).0 += n;
                }
                for (k, (n, ex)) in t.invalid {
                    all.invalid.entry(k).or_insert((0, ex)).0 += n;
                }
            });
        }
    });
    let t = total.into_inner().unwrap();
    println!("modules     {} .spv, {} pass spirv-val", t.modules, t.valid);
    println!(
        "containers  {}: {} emitted, {} refused by the CFG check ({} of those pass spirv-val unchecked), {} other errors",
        t.containers,
        t.emitted,
        t.rejected,
        t.rejected_valid,
        t.unsupported.values().map(|v| v.0).sum::<usize>()
    );
    let mut u: Vec<_> = t.unsupported.into_iter().collect();
    u.sort_by_key(|a| std::cmp::Reverse(a.1.0));
    for (k, (n, ex)) in u.iter().take(20) {
        println!("  unsupported {n:5}  {k}  (e.g. {ex})");
    }
    let mut v: Vec<_> = t.invalid.into_iter().collect();
    v.sort_by_key(|a| std::cmp::Reverse(a.1.0));
    for ((kind, rule), (n, ex)) in v.iter().take(30) {
        println!(
            "  invalid {kind:9} {n:5}  {rule}\n      e.g. {}",
            ex.lines().take(4).collect::<Vec<_>>().join("\n           ")
        );
    }
    let failed = v.iter().map(|x| x.1.0).sum::<usize>();
    if failed > 0 {
        std::process::exit(1);
    }
}

fn check(path: &Path, out_dir: Option<&Path>, t: &mut Tally, dis: bool) {
    let name = path.file_name().unwrap().to_string_lossy().to_string();
    let bytes = std::fs::read(path).expect("read");
    let record = |kind: &'static str, bytes: &[u8], t: &mut Tally| -> bool {
        if dis {
            disassemble(bytes);
        }
        match validate_spirv(bytes) {
            Ok(()) => true,
            Err(e) => {
                t.invalid
                    .entry((kind, rule(&e)))
                    .or_insert((0, format!("{name}: {e}")))
                    .0 += 1;
                false
            }
        }
    };
    if name.ends_with(".spv") {
        t.modules += 1;
        if record("module", &bytes, t) {
            t.valid += 1;
        }
        return;
    }
    let Some(stage) = stage_of(&name) else {
        return;
    };
    t.containers += 1;
    match victory_shader::emit::translate_spirv(&bytes, stage, true) {
        Ok(spv) => {
            t.emitted += 1;
            let raw = spv.as_bytes();
            if !record("emitted", &raw, t)
                && let Some(d) = out_dir
            {
                let _ = std::fs::write(d.join(name.replace(".bin", ".invalid.spv")), &raw);
            }
        }
        Err(e) if e.to_string().contains("unstructured SPIR-V CFG") => {
            t.rejected += 1;
            let Ok(spv) = victory_shader::emit::translate_spirv(&bytes, stage, false) else {
                return;
            };
            let raw = spv.as_bytes();
            if let Some(d) = out_dir {
                let _ = std::fs::write(d.join(name.replace(".bin", ".spv")), &raw);
            }
            if record("rejected", &raw, t) {
                t.rejected_valid += 1;
            }
        }
        Err(e) => {
            let st = e.to_string();
            t.unsupported.entry(st).or_insert((0, name)).0 += 1;
        }
    }
}

fn disassemble(bytes: &[u8]) {
    let Ok(mut child) = Command::new("spirv-dis")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
    else {
        return;
    };
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    let out = child.wait_with_output().unwrap();
    print!("{}", String::from_utf8_lossy(&out.stdout));
}
