//! What a smoke run checks in seconds, before it takes its place in the GPU
//! queue: a run that cannot answer costs 5 minutes of the one GPU, and the
//! turn of every session behind it. Each check is a plain function of what
//! it is given; `smoke` gathers the facts.

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use anyhow::{Context, Result, bail, ensure};
use walkdir::WalkDir;

/// What the recorder writes to the capture folder, in MB, at most (1.27 GB
/// in 30 s was seen on a card with 16 GB; this is a floor, not a size).
const CAPTURE_MB: f64 = 1500.0;
/// How much the speed test writes.
const PROBE_MB: usize = 128;

/// The `--out` folder must be new or empty: an old run's frames and saves
/// would pass for this one's.
pub fn out_is_free(dir: &Path) -> Result<()> {
    match std::fs::read_dir(dir) {
        Ok(mut entries) => ensure!(entries.next().is_none(), "{} is not empty", dir.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => bail!("reading {}: {e}", dir.display()),
    }
    Ok(())
}

/// The `VICTORY_*` names in a file's bytes (a build's strings, or a source).
pub fn names_in(bytes: &[u8]) -> BTreeSet<String> {
    let key = b"VICTORY_";
    let mut names = BTreeSet::new();
    let mut at = 0;
    while let Some(i) = bytes[at..].windows(key.len()).position(|w| w == key) {
        let start = at + i;
        let end = bytes[start..]
            .iter()
            .position(|b| !(b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_'))
            .map_or(bytes.len(), |n| start + n);
        // The linker lays string literals end to end with no separator: a
        // run of name characters can hold several names, each from its key.
        let run = &bytes[start..end];
        let mut cuts: Vec<usize> =
            run.windows(key.len()).enumerate().filter(|(_, w)| *w == key).map(|(i, _)| i).collect();
        cuts.push(run.len());
        for pair in cuts.windows(2) {
            names.insert(String::from_utf8_lossy(&run[pair[0]..pair[1]]).into_owned());
        }
        at = end.max(start + key.len());
    }
    names
}

/// Every name the sources of the title mention (`crates`, `apps`).
pub fn names_in_tree(tree: &Path) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for dir in ["crates", "apps"] {
        for entry in WalkDir::new(tree.join(dir))
            .into_iter()
            .filter_entry(|e| e.file_name() != "target")
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|x| x == "rs"))
        {
            if let Ok(bytes) = std::fs::read(entry.path()) {
                names.extend(names_in(&bytes));
            }
        }
    }
    names
}

/// The switches in `envs` that the build does not know, each with the
/// nearest it does (a typo is then a refusal, not a run on defaults). In a
/// build, a number literal after a name (`"1"`) may follow it with no
/// separator: a name found so is known. A name found only run on into other
/// letters is refused with what was found, which tells a cut name from one
/// the build keeps next to a literal.
pub fn unknown_switches(envs: &[(String, String)], known: &BTreeSet<String>) -> Vec<String> {
    let found = |name: &str| {
        known.iter().any(|k| {
            k.strip_prefix(name)
                .is_some_and(|rest| rest.bytes().all(|b| b.is_ascii_digit()))
        })
    };
    envs.iter()
        .filter(|(name, _)| !found(name))
        .map(|(name, _)| {
            let longer: Vec<&str> = known
                .iter()
                .filter(|k| k.starts_with(name.as_str()))
                .map(String::as_str)
                .collect();
            let near = known.iter().map(|k| (distance(name, k), k)).min();
            match near {
                _ if !longer.is_empty() => {
                    format!("{name} (found only as the start of {})", longer.join(", "))
                }
                Some((d, k)) if d <= 3 => format!("{name} (did you mean {k}?)"),
                _ => name.clone(),
            }
        })
        .collect()
}

/// Edit distance, as the typos of a name need.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (diagonal + usize::from(ca != *cb)).min(above + 1).min(row[j] + 1);
            diagonal = above;
        }
    }
    row[b.len()]
}

/// The MB/s a capture folder's disk needs to write what the recorder keeps
/// within `VICTORY_RECORD_LIMIT_S` (unset or 0: no limit, none needed).
pub fn disk_need(limit_s: Option<&str>) -> Option<f64> {
    let limit: u64 = match limit_s {
        Some(v) => v.trim().parse().ok()?,
        None => 0,
    };
    (limit > 0).then(|| CAPTURE_MB / limit as f64)
}

/// The write speed of the disk of `dir` (or of its nearest folder that
/// exists), in MB/s, with the data on the disk when the clock stops.
pub fn disk_speed(dir: &Path) -> Result<f64> {
    let mut at = dir;
    while !at.is_dir() {
        at = at.parent().context("no folder of this path exists")?;
    }
    let file = at.join(format!(".xtask-speed-{}", std::process::id()));
    let chunk: Vec<u8> = (0..1 << 20).map(|i: u32| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
    let timed = (|| -> Result<f64> {
        let mut out = std::fs::File::create(&file)?;
        let start = Instant::now();
        for _ in 0..PROBE_MB {
            out.write_all(&chunk)?;
        }
        out.sync_all()?;
        Ok(PROBE_MB as f64 / start.elapsed().as_secs_f64().max(1e-3))
    })();
    let _ = std::fs::remove_file(&file);
    timed.with_context(|| format!("writing a test file in {}", at.display()))
}

/// Whether a disk of `speed` MB/s keeps up with `need`.
pub fn disk_fast_enough(speed: f64, need: f64) -> bool {
    speed >= need
}

/// The tree (a folder with `.git` and `Cargo.toml`) a build sits in.
pub fn tree_of(exe: &Path) -> Option<PathBuf> {
    // A relative path's last ancestor is the empty path (the current folder).
    let exe = std::path::absolute(exe).ok()?;
    exe.ancestors().skip(1).find(|d| d.join(".git").exists() && d.join("Cargo.toml").is_file()).map(Path::to_owned)
}

/// The newest change of a source of the title in `tree`.
pub fn newest_source(tree: &Path) -> Option<SystemTime> {
    let walk = |dir: &str| {
        WalkDir::new(tree.join(dir))
            .into_iter()
            .filter_entry(|e| e.file_name() != "target")
            .filter_map(Result::ok)
            .filter(|e| {
                e.path().extension().is_some_and(|x| ["rs", "toml", "hlsl", "hlsli"].iter().any(|k| x == *k))
            })
            .filter_map(|e| e.metadata().ok()?.modified().ok())
            .max()
    };
    let lock = ["Cargo.lock", "Cargo.toml"].iter().filter_map(|f| tree.join(f).metadata().ok()?.modified().ok()).max();
    [walk("crates"), walk("apps"), lock].into_iter().flatten().max()
}

/// Whether a build made at `built` is older than a source of its tree.
pub fn is_stale(built: SystemTime, newest: SystemTime) -> bool {
    newest > built
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xtask-preflight-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn an_out_folder_is_new_or_empty() {
        let dir = temp("out");
        out_is_free(&dir).unwrap();
        out_is_free(&dir.join("not-yet")).unwrap();
        std::fs::write(dir.join("log.txt"), "x").unwrap();
        let error = out_is_free(&dir).unwrap_err().to_string();
        assert!(error.contains("is not empty"), "{error}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn names_laid_end_to_end_are_each_read() {
        let known = names_in(b"\0VICTORY_PROBE_COUNTVICTORY_GPU_TIMINGVICTORY_PROBE_COUNT_BYTES\0");
        assert_eq!(
            known,
            BTreeSet::from([
                "VICTORY_PROBE_COUNT".into(),
                "VICTORY_GPU_TIMING".into(),
                "VICTORY_PROBE_COUNT_BYTES".into()
            ])
        );
    }

    #[test]
    fn names_are_read_from_bytes_and_a_typo_is_refused_with_the_near_one() {
        let known = names_in(b"\0VICTORY_PROBE_LOOPS\0x VICTORY_CAPTURE=1 VICTORY_ ");
        assert_eq!(known, BTreeSet::from(["VICTORY_PROBE_LOOPS".into(), "VICTORY_CAPTURE".into(), "VICTORY_".into()]));
        let envs = vec![
            ("VICTORY_PROBE_LOOPS".to_owned(), "all".to_owned()),
            ("VICTORY_PROBE_LOOP".to_owned(), "all".to_owned()),
            ("VICTORY_ZZZZZZZZZZZZZZZ".to_owned(), "1".to_owned()),
        ];
        let bad = unknown_switches(&envs, &known);
        assert_eq!(bad.len(), 2, "{bad:?}");
        assert!(bad[0].contains("found only as the start of VICTORY_PROBE_LOOPS"), "{bad:?}");
        assert_eq!(bad[1], "VICTORY_ZZZZZZZZZZZZZZZ");
    }

    #[test]
    fn a_name_run_on_into_a_number_literal_is_known() {
        let known = names_in(b"\0VICTORY_RECORD_FRAMESVICTORY_RECORD_ALWAYS1VICTORY_RECORD_WHEN\0");
        assert_eq!(
            known,
            BTreeSet::from([
                "VICTORY_RECORD_FRAMES".into(),
                "VICTORY_RECORD_ALWAYS1".into(),
                "VICTORY_RECORD_WHEN".into()
            ])
        );
        let envs = vec![
            ("VICTORY_RECORD_ALWAYS".to_owned(), "1".to_owned()),
            ("VICTORY_RECORD_WHEN".to_owned(), "x".to_owned()),
        ];
        assert!(unknown_switches(&envs, &known).is_empty());
    }

    #[test]
    fn the_disk_must_keep_up_with_the_record_limit() {
        assert_eq!(disk_need(None), None, "no limit when unset");
        assert_eq!(disk_need(Some("20")), Some(75.0));
        assert_eq!(disk_need(Some("25")), Some(60.0));
        assert_eq!(disk_need(Some("0")), None, "no limit: nothing is given up");
        assert_eq!(disk_need(Some("x")), None);
        assert!(disk_fast_enough(80.0, 75.0));
        assert!(!disk_fast_enough(30.0, 75.0));
    }

    #[test]
    fn a_disk_is_measured_where_its_nearest_folder_is() {
        let dir = temp("disk");
        let speed = disk_speed(&dir.join("a").join("b")).unwrap();
        assert!(speed > 0.0);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "the test file is gone");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_build_older_than_its_sources_is_stale() {
        let now = SystemTime::now();
        assert!(is_stale(now - Duration::from_secs(60), now));
        assert!(!is_stale(now, now - Duration::from_secs(60)));
        let dir = temp("tree");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "").unwrap();
        std::fs::create_dir_all(dir.join("crates/a/src")).unwrap();
        std::fs::write(dir.join("crates/a/src/lib.rs"), "").unwrap();
        let exe = dir.join("target/diag/victory.exe");
        assert_eq!(tree_of(&exe).as_deref(), Some(dir.as_path()));
        assert!(newest_source(&dir).is_some());
        assert!(tree_of(&std::env::temp_dir().join("nowhere/victory.exe")).is_none());
        // Relative to the current folder (tests run in this tree).
        assert!(tree_of(Path::new("target/diag/victory.exe")).is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
