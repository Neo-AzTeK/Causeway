//! `cargo xtask refcmp`: our frame against the closest picture of the real
//! game, in numbers per named region.
//!
//! The reference folder lives outside the repository (rule #1). It holds
//! `regions.toml`, which names the scenes we judge, and the pictures (JPEG or
//! PNG frames of game footage). One scene is a table:
//!
//! ```toml
//! [window]
//! refs = ["yt-frames/t071.jpg", "yt-frames"]   # a file, or a folder of pictures
//! size = [1920, 1080]                          # the size our rectangles are given for
//! ours_box = [505, 68, 1222, 910]              # a landmark in our frame ...
//! ref_box  = [520, 70, 1240, 925]              # ... and the same one in the pictures
//! valid    = [0, 14, 1920, 1066]               # the part of a picture that is picture
//! [window.regions]
//! wall = [0, 200, 300, 900]                    # rectangles of our frame
//! ```
//!
//! For each of our frames: the scene's pictures are compared with it by the
//! structure of both (edge strength on a downscaled grid, normalised, so
//! brightness does not matter: ours is often several stops darker). The
//! landmark boxes give the mapping; a scale and shift search refines it. The
//! best picture of the best scene above [`MATCH_MIN`] is the frame's
//! reference. Then, over the pixels that map into the picture, per region:
//! the median linear luminance and mean sRGB colour of both, and the
//! difference in stops (log2 of ours over theirs).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use clap::Args;

use crate::report::sheet::{Image, decode as decode_plain_png};

/// The environment variable that names the reference folder when `--refs`
/// is not given.
pub const REFS_ENV: &str = "VICTORY_REF_DIR";
const SCENES_FILE: &str = "regions.toml";
/// Structure score from which a frame counts as showing a scene: frames of
/// other scenes (boot art, the menu, the yard) score 0.1 and under even after
/// the best shift; the same shot, 0.3 (the room still arriving) to 0.7.
const MATCH_MIN: f64 = 0.25;
/// Structure score from which an alignment is trusted for picking a scene's
/// representative frame.
const STRONG: f64 = 0.5;
/// Structure score at the declared mapping under which a picture is not
/// aligned further.
const PRE_MIN: f64 = 0.15;
/// Cells (of the coarse grid) a score needs, else it is not trusted.
const MIN_CELLS: usize = 100;
/// Grid steps in nominal pixels of the coarse and fine searches.
const COARSE: usize = 8;
const FINE: usize = 4;
/// Region numbers are taken on every second pixel of both axes.
const STRIDE: usize = 2;
/// A region is "within" the reference when its luminance is this many stops
/// from it at most.
const TOLERANCE: f64 = 1.0;
/// Added to a luminance before the log, so a crushed region reads as a number.
const FLOOR: f64 = 1e-5;
/// The name of the pseudo-region that is the whole frame.
const NAME_FRAME: &str = "frame";

#[derive(Args)]
pub struct Refcmp {
    /// A picture (a saved frame, a replay's `replay.png`), or a run folder
    /// (its `frames/`).
    target: PathBuf,
    /// The reference folder (outside the repository), with `regions.toml`.
    /// Default: the `VICTORY_REF_DIR` environment variable.
    #[arg(long)]
    refs: Option<PathBuf>,
    /// For a folder: only every n-th saved frame.
    #[arg(long, default_value_t = 1)]
    every: usize,
    /// For a folder: only this frame number, in full.
    #[arg(long)]
    frame: Option<u64>,
    /// For a folder: print every matched frame's region table, not only the
    /// best frame's of each scene.
    #[arg(long)]
    all: bool,
}

pub fn run(args: &Refcmp) -> Result<()> {
    let dir = refs_dir(args.refs.as_deref())
        .with_context(|| format!("give --refs <folder> or set {REFS_ENV}"))?;
    let scenes = load_scenes(&dir)?;
    let pictures = pictures_of(&args.target, args.every.max(1), args.frame)?;
    ensure!(
        !pictures.is_empty(),
        "no picture to compare in {}",
        args.target.display()
    );
    let single = pictures.len() == 1;
    let mut best: Vec<Option<(usize, Match)>> = (0..scenes.len()).map(|_| None).collect();
    let mut matched = vec![0usize; scenes.len()];
    let mut summary = Vec::new();
    for (index, path) in pictures.iter().enumerate() {
        let label = label_of(path);
        let ours = match read_file(path) {
            Ok(image) => image,
            Err(e) => {
                summary.push(format!("{label:>12}  not read: {e:#}"));
                continue;
            }
        };
        match analyse(&scenes, &ours)? {
            Outcome::Matched(m) => {
                summary.push(format!("{label:>12}  {}", m.headline(&scenes)));
                matched[m.scene] += 1;
                if single || args.all || args.frame.is_some() {
                    println!("{label}: {}\n{}", m.headline(&scenes), m.table());
                }
                let slot = &mut best[m.scene];
                if slot.as_ref().is_none_or(|(_, b)| m.closer_than(b)) {
                    *slot = Some((index, m));
                }
            }
            Outcome::Unmatched { scene, structure } => summary.push(format!(
                "{label:>12}  no scene (closest {}: structure {structure:.2}, needs {MATCH_MIN})",
                scenes[scene].name
            )),
        }
    }
    if !single {
        println!("{}", summary.join("\n"));
        for (scene, slot) in scenes.iter().zip(&best) {
            if let Some((index, m)) = slot
                && !args.all
                && args.frame.is_none()
            {
                println!(
                    "\nscene {}: frame closest to the reference {} ({} of {} frames matched)\n{}",
                    scene.name,
                    label_of(&pictures[*index]),
                    matched[m.scene],
                    pictures.len(),
                    m.table()
                );
            }
        }
    }
    Ok(())
}

/// The folder named by `--refs`, else by [`REFS_ENV`] when it is set and not
/// empty.
pub fn refs_dir(option: Option<&Path>) -> Option<PathBuf> {
    option.map(Path::to_path_buf).or_else(|| {
        std::env::var_os(REFS_ENV)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    })
}

/// The digest's lines for a run: one per scene any frame matched, else one
/// line saying so. Never fails a run: a reference folder that cannot be read
/// is one line.
pub fn digest_lines(dir: &Path, frames: &[PathBuf]) -> Vec<String> {
    let scenes = match load_scenes(dir) {
        Ok(s) => s,
        Err(e) => return vec![format!("reference compare: unavailable: {e:#}")],
    };
    let mut best: Vec<Option<(String, Match)>> = (0..scenes.len()).map(|_| None).collect();
    let mut matched = vec![0usize; scenes.len()];
    let mut stops: Vec<Vec<f64>> = vec![Vec::new(); scenes.len()];
    let mut closest: Option<(String, usize, f64)> = None;
    let mut unread = 0usize;
    for path in frames {
        let Ok(ours) = read_file(path) else {
            unread += 1;
            continue;
        };
        match analyse(&scenes, &ours) {
            Ok(Outcome::Matched(m)) => {
                matched[m.scene] += 1;
                let slot = &mut best[m.scene];
                stops[m.scene].push(m.whole().stops());
                if slot.as_ref().is_none_or(|(_, b)| m.closer_than(b)) {
                    *slot = Some((label_of(path), m));
                }
            }
            Ok(Outcome::Unmatched { scene, structure }) => {
                if closest.as_ref().is_none_or(|c| structure > c.2) {
                    closest = Some((label_of(path), scene, structure));
                }
            }
            Err(_) => unread += 1,
        }
    }
    let mut out = Vec::new();
    for (scene, slot) in scenes.iter().zip(&best) {
        if let Some((label, m)) = slot {
            let mut all = stops[m.scene].clone();
            all.sort_by(f64::total_cmp);
            out.push(format!(
                "reference {}: {} of {} frames match, whole-frame stops {:+.1}..{:+.1}; frame closest to the reference, {label}: {}",
                scene.name,
                matched[m.scene],
                frames.len(),
                all[0],
                all[all.len() - 1],
                m.line()
            ));
        }
    }
    if out.is_empty() {
        out.push(match closest {
            Some((label, scene, s)) => format!(
                "reference compare: no frame of {} matches a scene (closest: {label} to {}, \
                 structure {s:.2}, needs {MATCH_MIN})",
                frames.len(),
                scenes[scene].name
            ),
            None => format!("reference compare: no frame could be read ({unread} tried)"),
        });
    }
    out
}

/// What one picture measured against the closest reference of one scene.
#[derive(Debug)]
pub struct Judged {
    pub scene: String,
    pub reference: String,
    pub structure: f64,
    /// The whole frame: log2 of ours over theirs, and the mean byte difference.
    pub whole_stops: f64,
    pub whole_diff: f64,
    /// Per named region: name, stops, tint.
    pub regions: Vec<(String, f64, f64)>,
}

/// Measures `picture` against the reference folder `dir`, restricted to the
/// scene `only` when given. An error says why the picture matches no scene.
pub fn judge(dir: &Path, picture: &Path, only: Option<&str>) -> Result<Judged> {
    let scenes: Vec<Scene> = load_scenes(dir)?
        .into_iter()
        .filter(|s| only.is_none_or(|n| s.name == n))
        .collect();
    ensure!(
        !scenes.is_empty(),
        "{} has no scene named {}",
        dir.join(SCENES_FILE).display(),
        only.unwrap_or("?")
    );
    let ours = read_file(picture)?;
    match analyse(&scenes, &ours)? {
        Outcome::Matched(m) => Ok(Judged {
            scene: scenes[m.scene].name.clone(),
            reference: m.reference.clone(),
            structure: m.found.structure,
            whole_stops: m.whole().stops(),
            whole_diff: m.whole().diff,
            regions: m
                .named()
                .iter()
                .map(|r| (r.name.clone(), r.stops(), r.tint()))
                .collect(),
        }),
        Outcome::Unmatched { scene, structure } => anyhow::bail!(
            "matches no reference of {} (structure {structure:.2}, needs {MATCH_MIN})",
            scenes[scene].name
        ),
    }
}

// ---- pictures ----

/// Our frames named by `target`: the picture itself, or the `frame-<n>.png`
/// of a folder (its `frames/` when it has one), by frame number.
fn pictures_of(target: &Path, every: usize, only: Option<u64>) -> Result<Vec<PathBuf>> {
    if target.is_file() {
        return Ok(vec![target.to_path_buf()]);
    }
    let folder = if target.join("frames").is_dir() {
        target.join("frames")
    } else {
        target.into()
    };
    let mut found: Vec<(u64, PathBuf)> = std::fs::read_dir(&folder)
        .with_context(|| format!("reading {}", folder.display()))?
        .filter_map(|e| {
            let path = e.ok()?.path();
            let n = path
                .file_name()?
                .to_str()?
                .strip_prefix("frame-")?
                .strip_suffix(".png")?;
            Some((n.parse().ok()?, path))
        })
        .collect();
    found.sort();
    Ok(found
        .into_iter()
        .filter(|(n, _)| only.is_none_or(|o| o == *n))
        .enumerate()
        .filter(|(i, _)| only.is_some() || i % every == 0)
        .map(|(_, (_, p))| p)
        .collect())
}

fn label_of(path: &Path) -> String {
    let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("?");
    name.strip_prefix("frame-").unwrap_or(name).to_owned()
}

fn read_file(path: &Path) -> Result<Image> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    read_picture(&bytes).with_context(|| format!("{}", path.display()))
}

/// A JPEG or an 8-bit RGB(A) PNG, any row filter.
fn read_picture(bytes: &[u8]) -> Result<Image> {
    if bytes.starts_with(&[0xFF, 0xD8]) {
        let mut decoder = zune_jpeg::JpegDecoder::new(bytes);
        let rgb = decoder
            .decode()
            .map_err(|e| anyhow::anyhow!("jpeg: {e:?}"))?;
        let info = decoder.info().context("jpeg: no header")?;
        let (width, height) = (usize::from(info.width), usize::from(info.height));
        ensure!(rgb.len() == width * height * 3, "jpeg: not RGB");
        return Ok(Image { width, height, rgb });
    }
    if let Some(plain) = decode_plain_png(bytes) {
        return Ok(plain);
    }
    read_png(bytes).context("not a JPEG or an 8-bit RGB/RGBA PNG without interlacing")
}

fn read_png(png: &[u8]) -> Option<Image> {
    let mut rest = png.strip_prefix(b"\x89PNG\r\n\x1a\n")?;
    let (mut width, mut height, mut bpp) = (0usize, 0usize, 0usize);
    let mut data = Vec::new();
    while rest.len() >= 12 {
        let len = u32::from_be_bytes(rest[..4].try_into().ok()?) as usize;
        let body = rest.get(8..8usize.checked_add(len)?)?;
        match &rest[4..8] {
            b"IHDR" => {
                width = u32::from_be_bytes(body.get(..4)?.try_into().ok()?) as usize;
                height = u32::from_be_bytes(body.get(4..8)?.try_into().ok()?) as usize;
                bpp = match (body.get(8)?, body.get(9)?, body.get(12)?) {
                    (8, 2, 0) => 3,
                    (8, 6, 0) => 4,
                    _ => return None,
                };
            }
            b"IDAT" => data.extend_from_slice(body),
            _ => {}
        }
        rest = rest.get(len.checked_add(12)?..)?;
    }
    let stride = width.checked_mul(bpp)?;
    let raw = miniz_oxide::inflate::decompress_to_vec_zlib(&data).ok()?;
    if width == 0 || height == 0 || raw.len() != (stride + 1).checked_mul(height)? {
        return None;
    }
    let mut rows: Vec<u8> = Vec::with_capacity(stride * height);
    for (y, line) in raw.chunks_exact(stride + 1).enumerate() {
        let (filter, cur) = (line[0], &line[1..]);
        for x in 0..stride {
            let a = if x >= bpp {
                rows[y * stride + x - bpp]
            } else {
                0
            };
            let b = if y > 0 { rows[(y - 1) * stride + x] } else { 0 };
            let c = if x >= bpp && y > 0 {
                rows[(y - 1) * stride + x - bpp]
            } else {
                0
            };
            let add = match filter {
                0 => 0,
                1 => a,
                2 => b,
                3 => ((u16::from(a) + u16::from(b)) / 2) as u8,
                4 => paeth(a, b, c),
                _ => return None,
            };
            rows.push(cur[x].wrapping_add(add));
        }
    }
    let rgb = if bpp == 3 {
        rows
    } else {
        rows.as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2]])
            .collect()
    };
    Some(Image { width, height, rgb })
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let (ia, ib, ic) = (i32::from(a), i32::from(b), i32::from(c));
    let p = ia + ib - ic;
    let (pa, pb, pc) = ((p - ia).abs(), (p - ib).abs(), (p - ic).abs());
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

// ---- scenes ----

#[derive(Clone, Copy, Debug, PartialEq)]
struct Rect {
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
}

impl Rect {
    fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x0 && x < self.x1 && y >= self.y0 && y < self.y1
    }

    fn grown(&self, by: f64) -> Rect {
        Rect {
            x0: self.x0 - by,
            y0: self.y0 - by,
            x1: self.x1 + by,
            y1: self.y1 + by,
        }
    }

    fn centre(&self) -> (f64, f64) {
        ((self.x0 + self.x1) / 2.0, (self.y0 + self.y1) / 2.0)
    }
}

/// Where a reference picture's pixels come from.
enum Source {
    File(PathBuf),
    #[cfg(test)]
    Memory(Image),
}

struct Reference {
    name: String,
    source: Source,
    coarse: Field,
    fine: Field,
}

struct Scene {
    name: String,
    /// The size our rectangles are given for, and the pictures' size the
    /// `ref_box` and `valid` rectangles are given for.
    size: (f64, f64),
    ref_size: (f64, f64),
    map: Map,
    /// Where our frame is scored against a picture: the landmark and a margin.
    area: Rect,
    /// The part of a picture that is picture, not bars.
    valid: Rect,
    regions: Vec<(String, Rect)>,
    refs: Vec<Reference>,
}

impl Reference {
    fn new(name: String, source: Source, image: &Image, scene_ref_size: (f64, f64)) -> Reference {
        Reference {
            name,
            source,
            coarse: Field::new(image, COARSE, scene_ref_size.0),
            fine: Field::new(image, FINE, scene_ref_size.0),
        }
    }

    fn image(&self) -> Result<Image> {
        match &self.source {
            Source::File(path) => read_file(path),
            #[cfg(test)]
            Source::Memory(image) => Ok(Image {
                width: image.width,
                height: image.height,
                rgb: image.rgb.clone(),
            }),
        }
    }
}

fn load_scenes(dir: &Path) -> Result<Vec<Scene>> {
    let file = dir.join(SCENES_FILE);
    let text = std::fs::read_to_string(&file)
        .with_context(|| format!("reading {} (the reference folder's scenes)", file.display()))?;
    let scenes = parse_scenes(&text, |name| pictures_named(dir, name))?;
    ensure!(!scenes.is_empty(), "{} names no scene", file.display());
    Ok(scenes)
}

/// The pictures a `refs` entry names: a file, or the pictures of a folder.
fn pictures_named(dir: &Path, entry: &str) -> Result<Vec<(String, Image, Source)>> {
    let path = dir.join(entry);
    let paths: Vec<PathBuf> = if path.is_dir() {
        let mut v: Vec<PathBuf> = std::fs::read_dir(&path)
            .with_context(|| format!("reading {}", path.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                matches!(
                    p.extension()
                        .and_then(|e| e.to_str())
                        .map(str::to_ascii_lowercase)
                        .as_deref(),
                    Some("jpg" | "jpeg" | "png")
                )
            })
            .collect();
        v.sort();
        v
    } else {
        vec![path]
    };
    paths
        .into_iter()
        .map(|p| {
            let image = read_file(&p)?;
            let name = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("?")
                .to_owned();
            Ok((name, image, Source::File(p)))
        })
        .collect()
}

/// Reads `regions.toml`. `pictures` loads the pictures one `refs` entry names.
fn parse_scenes(
    text: &str,
    pictures: impl Fn(&str) -> Result<Vec<(String, Image, Source)>>,
) -> Result<Vec<Scene>> {
    let table: toml::Table = text.parse().context("parsing the scenes file")?;
    let mut scenes = Vec::new();
    for (name, value) in &table {
        let t = value
            .as_table()
            .with_context(|| format!("scene {name}: not a table"))?;
        let rect = |key: &str| -> Result<Option<Rect>> {
            let Some(v) = t.get(key) else { return Ok(None) };
            rect_of(v)
                .with_context(|| format!("scene {name}: {key} is [x0, y0, x1, y1]"))
                .map(Some)
        };
        let pair = |key: &str| -> Result<Option<(f64, f64)>> {
            let Some(v) = t.get(key) else { return Ok(None) };
            let a = v.as_array().filter(|a| a.len() == 2);
            let n: Option<Vec<f64>> = a.and_then(|a| a.iter().map(number).collect());
            let n = n.with_context(|| format!("scene {name}: {key} is [w, h]"))?;
            Ok(Some((n[0], n[1])))
        };
        let size = pair("size")?.unwrap_or((1920.0, 1080.0));
        let ref_size = pair("ref_size")?.unwrap_or(size);
        let ours_box = rect("ours_box")?.with_context(|| format!("scene {name}: no ours_box"))?;
        let ref_box = rect("ref_box")?.with_context(|| format!("scene {name}: no ref_box"))?;
        let valid = rect("valid")?.unwrap_or(Rect {
            x0: 0.0,
            y0: 0.0,
            x1: ref_size.0,
            y1: ref_size.1,
        });
        let area = rect("match_box")?.unwrap_or_else(|| ours_box.grown(150.0));
        let mut regions = Vec::new();
        if let Some(r) = t.get("regions") {
            let r = r
                .as_table()
                .with_context(|| format!("scene {name}: regions is a table"))?;
            for (region, v) in r {
                let rect = rect_of(v).with_context(|| {
                    format!("scene {name}: region {region} is [x0, y0, x1, y1]")
                })?;
                regions.push((region.clone(), rect));
            }
        }
        let entries: Vec<&str> = t
            .get("refs")
            .and_then(|r| r.as_array())
            .with_context(|| format!("scene {name}: refs is a list of files or folders"))?
            .iter()
            .map(|v| {
                v.as_str()
                    .with_context(|| format!("scene {name}: refs holds strings"))
            })
            .collect::<Result<_>>()?;
        let mut refs = Vec::new();
        for entry in entries {
            for (picture, image, source) in pictures(entry)? {
                refs.push(Reference::new(picture, source, &image, ref_size));
            }
        }
        ensure!(!refs.is_empty(), "scene {name}: no reference pictures");
        scenes.push(Scene {
            name: name.clone(),
            size,
            ref_size,
            map: Map::from_boxes(ours_box, ref_box),
            area,
            valid,
            regions,
            refs,
        });
    }
    Ok(scenes)
}

fn number(v: &toml::Value) -> Option<f64> {
    v.as_float().or_else(|| v.as_integer().map(|i| i as f64))
}

fn rect_of(v: &toml::Value) -> Option<Rect> {
    let n: Vec<f64> = v.as_array()?.iter().map(number).collect::<Option<_>>()?;
    let [x0, y0, x1, y1] = n[..] else { return None };
    (x1 > x0 && y1 > y0).then_some(Rect { x0, y0, x1, y1 })
}

// ---- structure and alignment ----

/// Edge strength of a picture on a coarse grid.
struct Field {
    w: usize,
    h: usize,
    /// Picture pixels per cell, and picture pixels per nominal pixel.
    cell: usize,
    scale: f64,
    grad: Vec<f32>,
}

impl Field {
    /// `step` nominal pixels per cell, for a picture whose full width is
    /// `nominal_w` nominal pixels.
    fn new(image: &Image, step: usize, nominal_w: f64) -> Field {
        let scale = image.width as f64 / nominal_w;
        let cell = ((step as f64 * scale).round() as usize).max(1);
        let (w, h) = (image.width / cell, image.height / cell);
        let mut luma = vec![0f32; w * h];
        for cy in 0..h {
            for cx in 0..w {
                let mut sum = 0u32;
                for y in cy * cell..(cy + 1) * cell {
                    let row = &image.rgb[(y * image.width + cx * cell) * 3..][..cell * 3];
                    for p in row.as_chunks::<3>().0 {
                        sum += 54 * u32::from(p[0]) + 183 * u32::from(p[1]) + 19 * u32::from(p[2]);
                    }
                }
                luma[cy * w + cx] = sum as f32 / (256.0 * 255.0 * (cell * cell) as f32);
            }
        }
        let mut grad = vec![0f32; w * h];
        for y in 1..h.saturating_sub(1) {
            for x in 1..w.saturating_sub(1) {
                let gx = luma[y * w + x + 1] - luma[y * w + x - 1];
                let gy = luma[(y + 1) * w + x] - luma[(y - 1) * w + x];
                grad[y * w + x] = gx.hypot(gy);
            }
        }
        Field {
            w,
            h,
            cell,
            scale,
            grad,
        }
    }

    /// A cell's centre, in nominal pixels.
    fn centre(&self, i: usize, j: usize) -> (f64, f64) {
        let c = self.cell as f64 / self.scale;
        ((i as f64 + 0.5) * c, (j as f64 + 0.5) * c)
    }

    /// Bilinear value at a nominal position; `None` outside the grid.
    fn sample(&self, x: f64, y: f64) -> Option<f32> {
        let c = self.cell as f64 / self.scale;
        let (u, v) = (x / c - 0.5, y / c - 0.5);
        if u < 0.0 || v < 0.0 || u >= (self.w - 1) as f64 || v >= (self.h - 1) as f64 {
            return None;
        }
        let (i, j) = (u as usize, v as usize);
        let (fx, fy) = ((u - i as f64) as f32, (v - j as f64) as f32);
        let g = |i: usize, j: usize| self.grad[j * self.w + i];
        Some(
            g(i, j) * (1.0 - fx) * (1.0 - fy)
                + g(i + 1, j) * fx * (1.0 - fy)
                + g(i, j + 1) * (1.0 - fx) * fy
                + g(i + 1, j + 1) * fx * fy,
        )
    }
}

/// How a picture of the reference lies over our frame:
/// `ref = ref_centre + a * k * (ours - ours_centre) + (dx, dy)`.
#[derive(Clone, Copy, Debug)]
struct Map {
    oc: (f64, f64),
    rc: (f64, f64),
    ax: f64,
    ay: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Params {
    k: f64,
    dx: f64,
    dy: f64,
}

impl Map {
    fn from_boxes(ours: Rect, theirs: Rect) -> Map {
        Map {
            oc: ours.centre(),
            rc: theirs.centre(),
            ax: (theirs.x1 - theirs.x0) / (ours.x1 - ours.x0),
            ay: (theirs.y1 - theirs.y0) / (ours.y1 - ours.y0),
        }
    }

    fn to_ref(self, x: f64, y: f64, p: Params) -> (f64, f64) {
        (
            self.rc.0 + self.ax * p.k * (x - self.oc.0) + p.dx,
            self.rc.1 + self.ay * p.k * (y - self.oc.1) + p.dy,
        )
    }
}

/// Normalised correlation of edge strength, ours against the picture under
/// the mapping, over our cells inside `area` that land inside `valid`. -1
/// when too few cells.
fn structure(ours: &Field, theirs: &Field, scene: &Scene, p: Params) -> f64 {
    let (mut n, mut sa, mut sb, mut saa, mut sbb, mut sab) = (0usize, 0f64, 0f64, 0f64, 0f64, 0f64);
    for j in 0..ours.h {
        for i in 0..ours.w {
            let (x, y) = ours.centre(i, j);
            if !scene.area.contains(x, y) {
                continue;
            }
            let (rx, ry) = scene.map.to_ref(x, y, p);
            if !scene.valid.contains(rx, ry) {
                continue;
            }
            let Some(b) = theirs.sample(rx, ry) else {
                continue;
            };
            let a = f64::from(ours.grad[j * ours.w + i]);
            let b = f64::from(b);
            n += 1;
            sa += a;
            sb += b;
            saa += a * a;
            sbb += b * b;
            sab += a * b;
        }
    }
    if n < MIN_CELLS {
        return -1.0;
    }
    let n = n as f64;
    let (va, vb) = (saa - sa * sa / n, sbb - sb * sb / n);
    if va <= 0.0 || vb <= 0.0 {
        return 0.0;
    }
    (sab - sa * sb / n) / (va * vb).sqrt()
}

#[derive(Clone, Copy, Debug)]
struct Found {
    reference: usize,
    params: Params,
    structure: f64,
}

/// The best picture of the scene for this frame and how it lies, if the
/// frame shows the scene.
fn locate(scene: &Scene, ours_coarse: &Field, ours_fine: &Field) -> (f64, Option<Found>) {
    let straight = |dx: f64, dy: f64, k: f64| Params { k, dx, dy };
    // Which picture: the declared mapping, with a little slack.
    let mut pick = (f64::MIN, 0usize);
    for (index, r) in scene.refs.iter().enumerate() {
        for dx in [-8.0, 0.0, 8.0] {
            for dy in [-8.0, 0.0, 8.0] {
                let s = structure(ours_coarse, &r.coarse, scene, straight(dx, dy, 1.0));
                if s > pick.0 {
                    pick = (s, index);
                }
            }
        }
    }
    if pick.0 < PRE_MIN {
        return (pick.0, None);
    }
    let r = &scene.refs[pick.1];
    // Coarse: scale and shift.
    let mut best = (f64::MIN, straight(0.0, 0.0, 1.0));
    for k in [0.96, 0.98, 1.0, 1.02, 1.04] {
        for dx in (-4..=4).map(|i| f64::from(i) * 8.0) {
            for dy in (-4..=4).map(|i| f64::from(i) * 8.0) {
                let p = straight(dx, dy, k);
                let s = structure(ours_coarse, &r.coarse, scene, p);
                if s > best.0 {
                    best = (s, p);
                }
            }
        }
    }
    // Fine: around the coarse answer.
    let c = best.1;
    let mut fine = (f64::MIN, c);
    for dk in [-0.01, 0.0, 0.01] {
        for dx in (-4..=4).map(|i| f64::from(i) * 2.0) {
            for dy in (-4..=4).map(|i| f64::from(i) * 2.0) {
                let p = straight(c.dx + dx, c.dy + dy, c.k + dk);
                let s = structure(ours_fine, &r.fine, scene, p);
                if s > fine.0 {
                    fine = (s, p);
                }
            }
        }
    }
    let found = Found {
        reference: pick.1,
        params: fine.1,
        structure: fine.0,
    };
    (fine.0, (fine.0 >= MATCH_MIN).then_some(found))
}

// ---- region numbers ----

struct RegionStat {
    name: String,
    /// Pixels measured (every STRIDE-th of the region that maps into the picture).
    #[allow(dead_code)]
    n: usize,
    ours_luma: f64,
    ref_luma: f64,
    ours_rgb: [f64; 3],
    ref_rgb: [f64; 3],
    /// Mean absolute difference of the sRGB bytes, over the three channels.
    diff: f64,
}

impl RegionStat {
    /// log2 of ours over theirs, in linear luminance.
    fn stops(&self) -> f64 {
        ((self.ours_luma + FLOOR) / (self.ref_luma + FLOOR)).log2()
    }

    /// log2 of ours over theirs in red over blue, from the mean colours:
    /// under 0 is cooler than the reference, over 0 warmer.
    fn tint(&self) -> f64 {
        let ratio = |c: &[f64; 3]| (c[0] + 1.0) / (c[2] + 1.0);
        (ratio(&self.ours_rgb) / ratio(&self.ref_rgb)).log2()
    }

    fn verdict(&self) -> &'static str {
        match self.stops() {
            s if s < -TOLERANCE => "dark",
            s if s > TOLERANCE => "bright",
            _ => "ok",
        }
    }
}

fn srgb_to_linear() -> [f32; 256] {
    let mut t = [0f32; 256];
    for (v, out) in t.iter_mut().enumerate() {
        let c = v as f32 / 255.0;
        *out = if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        };
    }
    t
}

/// Bilinear colour of a picture at pixel coordinates (centres at +0.5).
fn sample_rgb(image: &Image, x: f64, y: f64) -> Option<[f32; 3]> {
    let (u, v) = (x - 0.5, y - 0.5);
    if u < 0.0 || v < 0.0 || u >= (image.width - 1) as f64 || v >= (image.height - 1) as f64 {
        return None;
    }
    let (i, j) = (u as usize, v as usize);
    let (fx, fy) = ((u - i as f64) as f32, (v - j as f64) as f32);
    let at = |i: usize, j: usize, c: usize| f32::from(image.rgb[(j * image.width + i) * 3 + c]);
    let mut out = [0f32; 3];
    for (c, o) in out.iter_mut().enumerate() {
        *o = at(i, j, c) * (1.0 - fx) * (1.0 - fy)
            + at(i + 1, j, c) * fx * (1.0 - fy)
            + at(i, j + 1, c) * (1.0 - fx) * fy
            + at(i + 1, j + 1, c) * fx * fy;
    }
    Some(out)
}

fn median(v: &mut [f32]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let mid = v.len() / 2;
    f64::from(*v.select_nth_unstable_by(mid, f32::total_cmp).1)
}

/// The numbers of every region (and of the whole frame, last) for a frame
/// laid over a picture.
fn measure(scene: &Scene, ours: &Image, theirs: &Image, p: Params) -> Vec<RegionStat> {
    let lin = srgb_to_linear();
    let luma = |c: [f32; 3]| {
        let at = |v: f32| lin[(v + 0.5).clamp(0.0, 255.0) as usize];
        0.2126 * at(c[0]) + 0.7152 * at(c[1]) + 0.0722 * at(c[2])
    };
    let (fo, fr) = (
        ours.width as f64 / scene.size.0,
        theirs.width as f64 / scene.ref_size.0,
    );
    let whole = Rect {
        x0: 0.0,
        y0: 0.0,
        x1: scene.size.0,
        y1: scene.size.1,
    };
    let mut regions: Vec<(&str, Rect)> = scene
        .regions
        .iter()
        .map(|(n, r)| (n.as_str(), *r))
        .collect();
    regions.push((NAME_FRAME, whole));
    regions
        .into_iter()
        .map(|(name, rect)| {
            let (mut lo, mut lr) = (Vec::new(), Vec::new());
            let (mut co, mut cr, mut diff) = ([0f64; 3], [0f64; 3], 0f64);
            let x_end = ((rect.x1 * fo) as usize).min(ours.width);
            let y_end = ((rect.y1 * fo) as usize).min(ours.height);
            for y in ((rect.y0 * fo) as usize..y_end).step_by(STRIDE) {
                for x in ((rect.x0 * fo) as usize..x_end).step_by(STRIDE) {
                    let (nx, ny) = ((x as f64 + 0.5) / fo, (y as f64 + 0.5) / fo);
                    let (rx, ry) = scene.map.to_ref(nx, ny, p);
                    if !scene.valid.contains(rx, ry) {
                        continue;
                    }
                    let Some(t) = sample_rgb(theirs, rx * fr, ry * fr) else {
                        continue;
                    };
                    let i = (y * ours.width + x) * 3;
                    let o = [ours.rgb[i], ours.rgb[i + 1], ours.rgb[i + 2]].map(f32::from);
                    lo.push(luma(o));
                    lr.push(luma(t));
                    for c in 0..3 {
                        co[c] += f64::from(o[c]);
                        cr[c] += f64::from(t[c]);
                        diff += f64::from((o[c] - t[c]).abs());
                    }
                }
            }
            let n = lo.len();
            let div = n.max(1) as f64;
            RegionStat {
                name: name.to_owned(),
                n,
                ours_luma: median(&mut lo),
                ref_luma: median(&mut lr),
                ours_rgb: co.map(|c| c / div),
                ref_rgb: cr.map(|c| c / div),
                diff: diff / (3.0 * div),
            }
        })
        .collect()
}

// ---- one frame ----

struct Match {
    scene: usize,
    reference: String,
    found: Found,
    stats: Vec<RegionStat>,
}

enum Outcome {
    Matched(Match),
    /// The closest scene and its structure score.
    Unmatched {
        scene: usize,
        structure: f64,
    },
}

fn analyse(scenes: &[Scene], ours: &Image) -> Result<Outcome> {
    let mut closest = (0usize, f64::MIN);
    let mut chosen: Option<(usize, Found)> = None;
    for (index, scene) in scenes.iter().enumerate() {
        let coarse = Field::new(ours, COARSE, scene.size.0);
        let fine = Field::new(ours, FINE, scene.size.0);
        let (score, found) = locate(scene, &coarse, &fine);
        if score > closest.1 {
            closest = (index, score);
        }
        if let Some(f) = found
            && chosen
                .as_ref()
                .is_none_or(|(_, c)| f.structure > c.structure)
        {
            chosen = Some((index, f));
        }
    }
    let Some((index, found)) = chosen else {
        return Ok(Outcome::Unmatched {
            scene: closest.0,
            structure: closest.1,
        });
    };
    let scene = &scenes[index];
    let reference = &scene.refs[found.reference];
    let theirs = reference.image()?;
    ensure!(
        theirs.width > 1 && theirs.height > 1,
        "reference {} is empty",
        reference.name
    );
    let stats = measure(scene, ours, &theirs, found.params);
    Ok(Outcome::Matched(Match {
        scene: index,
        reference: reference.name.clone(),
        found,
        stats,
    }))
}

impl Match {
    /// Whether this frame is nearer the reference in brightness than `other`,
    /// among frames that are aligned well (a scene's best frame is not the
    /// best aligned one: washed-out frames align well too; nor the nearest of
    /// all: a half-arrived room can happen to be as bright).
    fn closer_than(&self, other: &Match) -> bool {
        let key = |m: &Match| {
            (
                m.found.structure < STRONG,
                m.whole().stops().abs(),
                -m.found.structure,
            )
        };
        key(self) < key(other)
    }

    fn whole(&self) -> &RegionStat {
        self.stats
            .last()
            .expect("the whole frame is always measured")
    }

    fn named(&self) -> &[RegionStat] {
        &self.stats[..self.stats.len() - 1]
    }

    /// "DARK" when most regions are more than a stop under the picture,
    /// "BRIGHT" when over, "OK" when most are within; else "MIXED".
    fn verdict(&self) -> &'static str {
        // No named region: the whole frame is the only one.
        let regions = if self.named().is_empty() {
            &self.stats[..]
        } else {
            self.named()
        };
        let count = |v: &str| regions.iter().filter(|r| r.verdict() == v).count();
        let half = regions.len().div_ceil(2);
        if count("dark") >= half {
            "DARK"
        } else if count("bright") >= half {
            "BRIGHT"
        } else if count("ok") >= half {
            "OK"
        } else {
            "MIXED"
        }
    }

    fn headline(&self, scenes: &[Scene]) -> String {
        let p = self.found.params;
        let w = self.whole();
        let within = self.named().iter().filter(|r| r.verdict() == "ok").count();
        format!(
            "{} vs {} structure {:.2} (scale {:.2}, shift {:+.0},{:+.0}); whole frame {:+.1} stops, \
             diff {:.0}/255; {within}/{} regions within {TOLERANCE} stop: {}",
            scenes[self.scene].name,
            self.reference,
            self.found.structure,
            p.k,
            p.dx,
            p.dy,
            w.stops(),
            w.diff,
            self.named().len(),
            self.verdict()
        )
    }

    /// The digest's text: the region numbers on one line.
    fn line(&self) -> String {
        let w = self.whole();
        let regions: Vec<String> = self
            .named()
            .iter()
            .map(|r| format!("{} {:+.1} {:+.1}", r.name, r.stops(), r.tint()))
            .collect();
        format!(
            "vs {} (structure {:.2}) {}; whole {:+.1} stops, diff {:.0}/255; regions stops \
             tint (stops: log2 of ours over the reference in linear luma; tint: the same in red \
             over blue, under 0 is cooler): {}",
            self.reference,
            self.found.structure,
            self.verdict(),
            w.stops(),
            w.diff,
            regions.join(", ")
        )
    }

    /// The region table of the command.
    fn table(&self) -> String {
        let mut out = format!(
            "  {:<18} {:>8} {:>8} {:>7} {:>6}  {:<15} {:<15} {:>5}\n",
            "region", "ours", "ref", "stops", "tint", "ours rgb", "ref rgb", "diff"
        );
        for r in &self.stats {
            let rgb = |c: &[f64; 3]| format!("{:3.0},{:3.0},{:3.0}", c[0], c[1], c[2]);
            out += &format!(
                "  {:<18} {:>8.4} {:>8.4} {:>+7.1} {:>+6.1}  {:<15} {:<15} {:>5.1} {}\n",
                r.name,
                r.ours_luma,
                r.ref_luma,
                r.stops(),
                r.tint(),
                rgb(&r.ours_rgb),
                rgb(&r.ref_rgb),
                r.diff,
                r.verdict()
            );
        }
        out + "  luma: median, linear light, 1 = white; stops: log2 ours/ref; tint: log2 of ours/ref in red over blue,\n  under 0 is cooler; rgb: mean sRGB bytes; diff: mean |ours - ref| of the bytes; dark/bright: over 1 stop off"
    }
}

#[cfg(test)]
mod tests;
