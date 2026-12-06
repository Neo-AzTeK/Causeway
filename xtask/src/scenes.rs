//! `cargo xtask scenes`: replay every saved scene of a library and judge it.
//!
//! The library is a manifest outside the repository (captures are gigabytes,
//! the reference pictures are the owner's). One table per scene:
//!
//! ```toml
//! refs = "<reference folder>"              # default for every scene
//! victory = "<path of victory.exe>"        # default for `--victory`
//!
//! [w12]
//! capture = "<capture folder>"             # what `victory replay` takes
//! presented = "<picture>"                  # the frame the title showed
//! ref_scene = "window"                     # the scene of <refs>/regions.toml
//! floor_psnr = 70.0                        # lowest PSNR against the presented picture (median loop)
//! [w12.regions]
//! wall = [-6.0, -3.0]                      # allowed stops (ours over the reference)
//! whole = [-5.0, -2.0]
//!
//! [w95]
//! status = "missing"
//! how = "record with ..."
//! ```
//!
//! Each recorded scene goes through the GPU queue (`xtask alone`), one at a
//! time; the replay's report gives load time, ms on the card and PSNR, and its
//! picture goes through `refcmp`. A number outside its floor fails the scene
//! and the command.
//!
//! PSNR is judged on the median loop: the loops of one replay differ by the
//! card's own variation (writes whose order the card picks: atomics, unordered
//! UAV writes from pixel shaders), and one loop of three can fall several dB
//! under the others. A change that breaks the frame moves every loop.

use std::fmt::Write as _;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use clap::Args;

use crate::queue::Priority;
use crate::refcmp::{self, Judged};

/// The environment variable naming the manifest when `--manifest` is not given.
pub const MANIFEST_ENV: &str = "CAUSEWAY_SCENES";
/// The pseudo-region of the whole frame in a scene's `regions`.
const WHOLE: &str = "whole";

#[derive(Args)]
pub struct Scenes {
    /// The scenes to run (default: every recorded one).
    names: Vec<String>,
    /// The manifest (default: the `CAUSEWAY_SCENES` environment variable).
    #[arg(long)]
    manifest: Option<PathBuf>,
    /// The diagnostics `victory.exe` (default: `victory` of the manifest).
    #[arg(long)]
    victory: Option<PathBuf>,
    /// Shaders for every replay (`--retranslate` output): one change judged
    /// on all scenes.
    #[arg(long)]
    shaders: Option<PathBuf>,
    /// Loops of each replay; PSNR is the median of them.
    #[arg(long, default_value_t = 3)]
    loops: u32,
    /// Where each scene's log and picture go (default: `runs/<time>` beside
    /// the manifest).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Where the replays wait in the GPU queue.
    #[arg(long, value_enum)]
    priority: Option<Priority>,
    /// Print the manifest's scenes and stop.
    #[arg(long)]
    list: bool,
}

/// A region's allowed stops.
#[derive(Clone, Debug, PartialEq)]
struct Band {
    region: String,
    lo: f64,
    hi: f64,
}

#[derive(Clone, Debug, PartialEq)]
enum Kind {
    Recorded { capture: PathBuf },
    /// Not recorded yet: how to record it.
    Missing { how: String },
}

#[derive(Clone, Debug, PartialEq)]
struct Scene {
    name: String,
    kind: Kind,
    presented: Option<PathBuf>,
    refs: Option<PathBuf>,
    ref_scene: Option<String>,
    floor_psnr: Option<f64>,
    bands: Vec<Band>,
}

#[derive(Debug, PartialEq)]
struct Manifest {
    victory: Option<PathBuf>,
    scenes: Vec<Scene>,
}

/// Paths in the manifest are relative to its folder.
fn parse_manifest(text: &str, base: &Path) -> Result<Manifest> {
    let table: toml::Table = text.parse().context("parsing the manifest")?;
    let path_of = |v: &toml::Value, what: &str| -> Result<PathBuf> {
        let s = v.as_str().with_context(|| format!("{what} is a string"))?;
        Ok(base.join(s))
    };
    let mut manifest = Manifest {
        victory: None,
        scenes: Vec::new(),
    };
    let mut refs_default = None;
    for (key, value) in &table {
        match (key.as_str(), value) {
            ("victory", v) => manifest.victory = Some(path_of(v, "victory")?),
            ("refs", v) => refs_default = Some(path_of(v, "refs")?),
            (name, toml::Value::Table(t)) => manifest.scenes.push(parse_scene(name, t, base)?),
            (other, _) => bail!("{other}: not a scene (a table) or a known key"),
        }
    }
    for scene in &mut manifest.scenes {
        if scene.refs.is_none() {
            scene.refs.clone_from(&refs_default);
        }
    }
    Ok(manifest)
}

fn parse_scene(name: &str, t: &toml::Table, base: &Path) -> Result<Scene> {
    let text = |key: &str| -> Result<Option<&str>> {
        t.get(key)
            .map(|v| {
                v.as_str()
                    .with_context(|| format!("scene {name}: {key} is a string"))
            })
            .transpose()
    };
    let number = |v: &toml::Value| v.as_float().or_else(|| v.as_integer().map(|i| i as f64));
    let kind = match text("status")?.unwrap_or("recorded") {
        "recorded" => Kind::Recorded {
            capture: base.join(
                text("capture")?.with_context(|| format!("scene {name}: no capture folder"))?,
            ),
        },
        "missing" => Kind::Missing {
            how: text("how")?.unwrap_or("not recorded yet").to_owned(),
        },
        other => bail!("scene {name}: status {other} is `recorded` or `missing`"),
    };
    let mut bands = Vec::new();
    if let Some(r) = t.get("regions") {
        let r = r
            .as_table()
            .with_context(|| format!("scene {name}: regions is a table"))?;
        for (region, v) in r {
            let pair: Option<Vec<f64>> = v
                .as_array()
                .filter(|a| a.len() == 2)
                .and_then(|a| a.iter().map(number).collect());
            let Some([lo, hi]) = pair.as_deref().and_then(|p| <[f64; 2]>::try_from(p).ok()) else {
                bail!("scene {name}: region {region} is [lowest stops, highest stops]");
            };
            ensure!(lo <= hi, "scene {name}: region {region}: {lo} is over {hi}");
            bands.push(Band {
                region: region.clone(),
                lo,
                hi,
            });
        }
    }
    Ok(Scene {
        name: name.to_owned(),
        kind,
        presented: text("presented")?.map(|p| base.join(p)),
        refs: text("refs")?.map(|p| base.join(p)),
        ref_scene: text("ref_scene")?.map(str::to_owned),
        floor_psnr: t
            .get("floor_psnr")
            .map(|v| number(v).with_context(|| format!("scene {name}: floor_psnr is a number")))
            .transpose()?,
        bands,
    })
}

/// What a replay's report said.
#[derive(Debug, Default, PartialEq)]
struct Facts {
    load_s: Option<f64>,
    gpu_ms: Option<f64>,
    /// The median loop (the one judged); infinite when the bytes are the
    /// presented ones.
    psnr: Option<f64>,
    /// Every loop's PSNR, in the order they ran (empty when not listed).
    loops: Vec<f64>,
}

/// The number that stands before `marker` in `line`.
fn before(line: &str, marker: &str) -> Option<f64> {
    line.split_once(marker)?.0.rsplit(' ').next()?.parse().ok()
}

fn parse_log(log: &str) -> Facts {
    let mut facts = Facts::default();
    for line in log.lines() {
        if facts.gpu_ms.is_none() && line.contains(" ms on the card (median of ") {
            facts.gpu_ms = before(line, " ms on the card");
        }
        if facts.load_s.is_none()
            && let Some((_, rest)) = line.split_once("loaded in ")
        {
            facts.load_s = rest.split(' ').next().and_then(|n| n.parse().ok());
        }
        if line.contains("picture: the same bytes") {
            facts.psnr = Some(f64::INFINITY);
        } else if let Some((_, rest)) = line.split_once("differs from the presented one, PSNR ") {
            facts.psnr = rest.split(' ').next().and_then(|n| n.parse().ok());
        }
        if let Some((_, list)) = line.split_once("pictures of the loops:")
            && let Some((_, list)) = list.split_once(": ")
        {
            facts.loops = list
                .split(", ")
                .filter_map(|p| p.split(' ').next()?.parse().ok())
                .collect();
        }
    }
    if let Some(median) = median(&facts.loops) {
        facts.psnr = Some(median);
    }
    facts
}

/// The middle value; of an even count the lower of the two middle ones.
fn median(values: &[f64]) -> Option<f64> {
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    v.get(v.len().saturating_sub(1) / 2).copied()
}

/// One judged number.
#[derive(Debug, PartialEq)]
struct Check {
    what: String,
    shown: String,
    ok: bool,
}

/// What came of one scene.
#[derive(Debug)]
enum Outcome {
    Missing(String),
    /// The replay did not run or did not report.
    Failed(String),
    Ran {
        facts: Facts,
        /// The refcmp numbers, or why there are none.
        refcmp: Option<std::result::Result<Judged, String>>,
    },
}

/// Every floor of the scene against what was measured. A floor without a
/// measurement fails.
fn checks(scene: &Scene, facts: &Facts, judged: Option<&std::result::Result<Judged, String>>) -> Vec<Check> {
    let mut out = Vec::new();
    if let Some(floor) = scene.floor_psnr {
        let (shown, ok) = match facts.psnr {
            Some(p) => {
                let loops = facts.loops.iter().map(|&l| fmt_db(l)).collect::<Vec<_>>().join("/");
                let of = if facts.loops.len() > 1 { format!(" median of {loops}") } else { String::new() };
                (format!("{} dB{of} (floor {floor:.1})", fmt_db(p)), p >= floor)
            }
            None => ("not reported".to_owned(), false),
        };
        out.push(Check {
            what: "psnr".to_owned(),
            shown,
            ok,
        });
    }
    for band in &scene.bands {
        let value = match judged {
            Some(Ok(j)) if band.region == WHOLE => Some(j.whole_stops),
            Some(Ok(j)) => j
                .regions
                .iter()
                .find(|r| r.0 == band.region)
                .map(|r| r.1),
            _ => None,
        };
        let (shown, ok) = match value {
            Some(v) => (
                format!("{v:+.1} stops (allowed {:+.1}..{:+.1})", band.lo, band.hi),
                (band.lo..=band.hi).contains(&v),
            ),
            None => ("no number".to_owned(), false),
        };
        out.push(Check {
            what: band.region.clone(),
            shown,
            ok,
        });
    }
    out
}

fn fmt_db(p: f64) -> String {
    if p.is_infinite() {
        "same".to_owned()
    } else {
        format!("{p:.1}")
    }
}

/// The table, and whether every scene held its floors.
fn table(rows: &[(Scene, Outcome)]) -> (String, bool) {
    let mut out = format!(
        "{:<12} {:>7} {:>8} {:>8}  {:<22} {}\n",
        "scene", "load s", "gpu ms", "psnr dB", "refcmp (vs closest reference)", "verdict"
    );
    let mut detail = String::new();
    let mut all_ok = true;
    for (scene, outcome) in rows {
        match outcome {
            Outcome::Missing(how) => {
                let _ = writeln!(out, "{:<12} {:>7} {:>8} {:>8}  {:<22} missing", scene.name, "-", "-", "-", "-");
                let _ = writeln!(detail, "  {}: missing; record it: {how}", scene.name);
            }
            Outcome::Failed(why) => {
                all_ok = false;
                let _ = writeln!(out, "{:<12} {:>7} {:>8} {:>8}  {:<22} FAIL (no replay)", scene.name, "-", "-", "-", "-");
                let _ = writeln!(detail, "  {}: {why}", scene.name);
            }
            Outcome::Ran { facts, refcmp } => {
                let list = checks(scene, facts, refcmp.as_ref());
                let ok = list.iter().all(|c| c.ok);
                all_ok &= ok;
                let cmp = match refcmp {
                    None => "-".to_owned(),
                    Some(Err(_)) => "no match".to_owned(),
                    Some(Ok(j)) => format!("{} {:+.1} stops", j.scene, j.whole_stops),
                };
                let num = |v: Option<f64>, f: fn(f64) -> String| v.map_or("-".to_owned(), f);
                let _ = writeln!(
                    out,
                    "{:<12} {:>7} {:>8} {:>8}  {:<22} {}",
                    scene.name,
                    num(facts.load_s, |v| format!("{v:.1}")),
                    num(facts.gpu_ms, |v| format!("{v:.1}")),
                    num(facts.psnr, fmt_db),
                    cmp,
                    if ok { "ok" } else { "FAIL" }
                );
                match refcmp {
                    Some(Ok(j)) => {
                        let _ = writeln!(
                            detail,
                            "  {}: vs {} (structure {:.2}), whole {:+.1} stops, diff {:.0}/255",
                            scene.name, j.reference, j.structure, j.whole_stops, j.whole_diff
                        );
                        let regions: Vec<String> = j
                            .regions
                            .iter()
                            .map(|r| format!("{} {:+.1}/{:+.1}", r.0, r.1, r.2))
                            .collect();
                        let _ = writeln!(detail, "    regions stops/tint: {}", regions.join(", "));
                    }
                    Some(Err(why)) => {
                        let _ = writeln!(detail, "  {}: refcmp: {why}", scene.name);
                    }
                    None => {}
                }
                for c in list.iter().filter(|c| !c.ok) {
                    let _ = writeln!(detail, "    below floor: {} {}", c.what, c.shown);
                }
            }
        }
    }
    (format!("{out}\n{detail}"), all_ok)
}

pub fn run(args: &Scenes) -> Result<()> {
    let path = args
        .manifest
        .clone()
        .or_else(|| std::env::var_os(MANIFEST_ENV).map(PathBuf::from))
        .with_context(|| format!("give --manifest <file> or set {MANIFEST_ENV}"))?;
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("reading {}", path.display()))?;
    let base = path.parent().unwrap_or(Path::new("."));
    let manifest = parse_manifest(&text, base)?;
    for name in &args.names {
        ensure!(
            manifest.scenes.iter().any(|s| &s.name == name),
            "no scene {name} in {}",
            path.display()
        );
    }
    let chosen: Vec<&Scene> = manifest
        .scenes
        .iter()
        .filter(|s| args.names.is_empty() || args.names.contains(&s.name))
        .collect();
    if args.list {
        for s in &chosen {
            match &s.kind {
                Kind::Recorded { capture } => println!("{}: {}", s.name, capture.display()),
                Kind::Missing { how } => println!("{}: missing; {how}", s.name),
            }
        }
        return Ok(());
    }
    let victory = args
        .victory
        .clone()
        .or(manifest.victory.clone())
        .context("give --victory <victory.exe> (a diagnostics build) or `victory` in the manifest")?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let out = args
        .out
        .clone()
        .unwrap_or_else(|| base.join("runs").join(stamp.to_string()));
    std::fs::create_dir_all(&out).with_context(|| format!("making {}", out.display()))?;
    let mut rows = Vec::new();
    for scene in chosen {
        let outcome = match &scene.kind {
            Kind::Missing { how } => Outcome::Missing(how.clone()),
            Kind::Recorded { capture } => replay_one(args, scene, capture, &victory, &out),
        };
        rows.push((scene.clone(), outcome));
    }
    let (text, ok) = table(&rows);
    println!("{text}");
    println!("logs and pictures: {}", out.display());
    ensure!(ok, "a scene is below its floor");
    Ok(())
}

/// Replays one scene through the GPU queue and measures its picture.
fn replay_one(args: &Scenes, scene: &Scene, capture: &Path, victory: &Path, out: &Path) -> Outcome {
    let picture = out.join(format!("{}.png", scene.name));
    let log = out.join(format!("{}.log", scene.name));
    let run = || -> Result<()> {
        ensure!(capture.is_dir(), "no capture folder {}", capture.display());
        let file = File::create(&log).with_context(|| format!("making {}", log.display()))?;
        let mut command = Command::new(std::env::current_exe()?);
        command.arg("alone");
        if let Some(p) = args.priority {
            command.arg("--priority").arg(format!("{p:?}").to_lowercase());
        }
        command
            .arg("--")
            .arg(victory)
            .arg("replay")
            .arg(capture)
            .arg("--loops")
            .arg(args.loops.to_string())
            .arg("--image")
            .arg(&picture);
        if let Some(s) = &args.shaders {
            command.arg("--shaders").arg(s);
        }
        let status = command
            .stdout(file.try_clone()?)
            .stderr(file)
            .status()
            .context("starting the replay")?;
        ensure!(status.success(), "the replay failed ({status}); see {}", log.display());
        Ok(())
    };
    if let Err(e) = run() {
        return Outcome::Failed(format!("{e:#}"));
    }
    let facts = std::fs::read_to_string(&log).map(|t| parse_log(&t)).unwrap_or_default();
    if facts.gpu_ms.is_none() {
        return Outcome::Failed(format!("the replay reported no frame time; see {}", log.display()));
    }
    let refcmp = scene.refs.as_ref().map(|dir| {
        refcmp::judge(dir, &picture, scene.ref_scene.as_deref()).map_err(|e| format!("{e:#}"))
    });
    Outcome::Ran { facts, refcmp }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = r#"
refs = "reference"
victory = "bin/victory.exe"

[w12]
capture = "caps/w12"
presented = "caps/w12/frame-0.png"
ref_scene = "window"
floor_psnr = 70
[w12.regions]
wall = [-6, -3.5]
whole = [-5.0, -2.0]

[w95]
status = "missing"
how = "record at w95"

[plain]
capture = "caps/plain"
floor_psnr = 60.5
"#;

    const LOG: &str = "\
replay: 665.20 ms on the card (median of 3)
  loops, ms: 668.00 665.20 664.00
  picture: differs from the presented one, PSNR 75.6 dB
  pictures of the loops: 3 different: 71.6 dB aaaaaaaa, 75.4 dB bbbbbbbb, 75.6 dB cccccccc
  note: loaded in 72.4 s: pipelines 61.0 s
";

    fn judged(stops: f64) -> Judged {
        Judged {
            scene: "window".into(),
            reference: "t075.jpg".into(),
            structure: 0.6,
            whole_stops: stops,
            whole_diff: 30.0,
            regions: vec![("wall".into(), -4.0, 0.1)],
        }
    }

    #[test]
    fn manifest_parses_scenes_floors_and_defaults() {
        let m = parse_manifest(MANIFEST, Path::new("lib")).unwrap();
        assert_eq!(m.victory, Some(Path::new("lib").join("bin/victory.exe")));
        assert_eq!(m.scenes.len(), 3);
        let w12 = m.scenes.iter().find(|s| s.name == "w12").unwrap();
        assert_eq!(w12.floor_psnr, Some(70.0));
        assert_eq!(w12.refs, Some(Path::new("lib").join("reference")));
        assert_eq!(w12.ref_scene.as_deref(), Some("window"));
        assert_eq!(w12.bands.len(), 2);
        assert!(matches!(&w12.kind, Kind::Recorded { capture } if capture.ends_with("w12")));
        let w95 = m.scenes.iter().find(|s| s.name == "w95").unwrap();
        assert!(matches!(&w95.kind, Kind::Missing { how } if how == "record at w95"));
        assert_eq!(m.scenes.iter().find(|s| s.name == "plain").unwrap().floor_psnr, Some(60.5));
    }

    #[test]
    fn manifest_rejects_bad_entries() {
        let b = Path::new(".");
        assert!(parse_manifest("[a]\nstatus = \"recorded\"", b).is_err(), "no capture");
        assert!(parse_manifest("[a]\ncapture = \"x\"\n[a.regions]\nr = [2, 1]", b).is_err());
        assert!(parse_manifest("[a]\ncapture = \"x\"\n[a.regions]\nr = [1]", b).is_err());
        assert!(parse_manifest("[a]\nstatus = \"later\"", b).is_err());
        assert!(parse_manifest("stray = 3", b).is_err());
    }

    #[test]
    fn log_gives_load_time_frame_time_and_median_loop() {
        let f = parse_log(LOG);
        assert_eq!(f.load_s, Some(72.4));
        assert_eq!(f.gpu_ms, Some(665.2));
        assert_eq!(f.psnr, Some(75.4));
        assert_eq!(f.loops, [71.6, 75.4, 75.6]);
        // One loop of three far under the others does not decide.
        let dip = LOG.replace("71.6 dB aaaaaaaa", "68.0 dB aaaaaaaa");
        assert_eq!(parse_log(&dip).psnr, Some(75.4));
        assert_eq!(median(&[3.0, 1.0, 2.0, 4.0]), Some(2.0));
        assert_eq!(median(&[]), None);
        assert_eq!(parse_log("x: 2.5 ms on the card (median of 1)\n  picture: the same bytes as presented\n").psnr, Some(f64::INFINITY));
        assert_eq!(parse_log("nothing"), Facts::default());
    }

    #[test]
    fn floors_judge_psnr_and_regions() {
        let m = parse_manifest(MANIFEST, Path::new(".")).unwrap();
        let w12 = &m.scenes[m.scenes.iter().position(|s| s.name == "w12").unwrap()];
        let f = parse_log(LOG);
        let good = Ok(judged(-3.0));
        assert!(checks(w12, &f, Some(&good)).iter().all(|c| c.ok));
        // Whole frame brighter than allowed.
        let bad = Ok(judged(-1.0));
        let c = checks(w12, &f, Some(&bad));
        assert_eq!(c.iter().filter(|c| !c.ok).map(|c| c.what.as_str()).collect::<Vec<_>>(), ["whole"]);
        // PSNR under the floor.
        let low = Facts { psnr: Some(69.9), ..Facts::default() };
        assert!(!checks(w12, &low, Some(&good))[0].ok);
        // No refcmp number: a region floor cannot be held.
        let none: std::result::Result<Judged, String> = Err("no match".into());
        assert!(checks(w12, &f, Some(&none)).iter().filter(|c| c.what != "psnr").all(|c| !c.ok));
        // No psnr reported fails a psnr floor.
        assert!(!checks(w12, &Facts::default(), Some(&good))[0].ok);
    }

    #[test]
    fn table_lists_every_scene_and_says_if_all_hold() {
        let m = parse_manifest(MANIFEST, Path::new(".")).unwrap();
        let by = |n: &str| m.scenes.iter().find(|s| s.name == n).unwrap().clone();
        let rows = vec![
            (by("w12"), Outcome::Ran { facts: parse_log(LOG), refcmp: Some(Ok(judged(-3.0))) }),
            (by("w95"), Outcome::Missing("record at w95".into())),
        ];
        let (text, ok) = table(&rows);
        assert!(ok, "{text}");
        assert!(text.contains("w12") && text.contains("75.4") && text.contains("665.2") && text.contains("72.4"), "{text}");
        assert!(text.contains("missing; record it: record at w95"), "{text}");
        let rows = vec![
            (by("w12"), Outcome::Ran { facts: parse_log(LOG), refcmp: Some(Ok(judged(-1.0))) }),
            (by("plain"), Outcome::Failed("the replay failed".into())),
        ];
        let (text, ok) = table(&rows);
        assert!(!ok);
        assert!(text.contains("below floor: whole -1.0 stops"), "{text}");
        assert!(text.contains("plain") && text.contains("FAIL (no replay)"), "{text}");
    }
}
