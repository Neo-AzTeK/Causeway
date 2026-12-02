//! Starting the recorder on a condition instead of a frame number
//! (`VICTORY_RECORD_WHEN`, docs/replay.md): a bug that shows later, in
//! another frame each run, is captured in the run where it shows.
//!
//! The host calls the functions below where it already knows the number
//! (submission time, a timed command, a dispatch's roots, a refused pipeline,
//! the presented picture). With no condition set they return at once. The
//! first condition that holds is kept ([`fired`]); `snap::present` arms the
//! recorder on it, so the capture is of the next whole frame after it.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

/// Where a dispatch's buffer address is taken from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// Root constants words `n` and `n + 1` (all constants roots of the
    /// dispatch counted as one run of words), as a 48-bit address: how
    /// a copy program is handed its source. A title puts other numbers there
    /// in other dispatches of a program: an address not aligned to a dword is
    /// skipped.
    Constants(u32),
    /// The `n`th root view.
    View(u32),
}

/// A condition (`VICTORY_RECORD_WHEN` lists them, comma separated).
#[derive(Clone, Debug, PartialEq)]
pub enum Cond {
    /// `slow-submission>=<ms>`: a host submission took that long.
    SlowSubmission { ms: f64 },
    /// `slow-dispatch:<program hash>>=<ms>`: a command of that program took
    /// that long on the GPU (`VICTORY_GPU_TIMING=1`).
    SlowDispatch { hash: String, ms: f64 },
    /// `root-word:<program hash>:<constants word>:<view dword>>=<value>`
    /// (the second field `v<n>` for the nth root view): dword `dword` of the
    /// buffer a dispatch of that program reads through [`Source`], read from
    /// its host copy, is at least `min`.
    RootWord { hash: String, from: Source, dword: u32, min: u32 },
    /// `refused>=<n>`: that many different pipelines were refused (a draw of
    /// each dropped) in one frame.
    Refused { n: u64 },
    /// `flat-picture`: the presented picture has no spread inside the
    /// letterbox for [`FLAT_FRAMES`] frames.
    FlatPicture,
}

/// Frames in a row a flat picture must last.
pub const FLAT_FRAMES: u32 = 3;

impl Cond {
    /// The condition as it is written.
    pub fn text(&self) -> String {
        match self {
            Cond::SlowSubmission { ms } => format!("slow-submission>={ms}"),
            Cond::SlowDispatch { hash, ms } => format!("slow-dispatch:{hash}>={ms}"),
            Cond::RootWord { hash, from, dword, min } => {
                let from = match from {
                    Source::Constants(n) => n.to_string(),
                    Source::View(n) => format!("v{n}"),
                };
                format!("root-word:{hash}:{from}:{dword}>={min:#x}")
            }
            Cond::Refused { n } => format!("refused>={n}"),
            Cond::FlatPicture => "flat-picture".to_owned(),
        }
    }
}

/// The conditions of a `VICTORY_RECORD_WHEN` text.
pub fn parse(text: &str) -> Result<Vec<Cond>, String> {
    text.split(',').map(str::trim).filter(|c| !c.is_empty()).map(one).collect()
}

fn number(text: &str) -> Result<u64, String> {
    let text = text.trim();
    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => text.parse(),
    }
    .map_err(|_| format!("`{text}` is not a number"))
}

fn millis(text: &str) -> Result<f64, String> {
    text.trim()
        .parse::<f64>()
        .ok()
        .filter(|ms| ms.is_finite() && *ms >= 0.0)
        .ok_or_else(|| format!("`{}` is not a time in ms", text.trim()))
}

fn one(text: &str) -> Result<Cond, String> {
    if text == "flat-picture" {
        return Ok(Cond::FlatPicture);
    }
    let (left, right) = text
        .split_once(">=")
        .ok_or_else(|| format!("condition `{text}` has no `>=`"))?;
    let fields: Vec<&str> = left.trim().split(':').map(str::trim).collect();
    let hash = |h: &str| -> Result<String, String> {
        if h.is_empty() || !h.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!("`{h}` is not a program hash"));
        }
        Ok(h.to_ascii_lowercase())
    };
    match fields.as_slice() {
        ["slow-submission"] => Ok(Cond::SlowSubmission { ms: millis(right)? }),
        ["slow-dispatch", h] => Ok(Cond::SlowDispatch { hash: hash(h)?, ms: millis(right)? }),
        ["root-word", h, from, dword] => {
            let from = match from.strip_prefix('v') {
                Some(n) => Source::View(number(n)? as u32),
                None => Source::Constants(number(from)? as u32),
            };
            let min = number(right)?;
            Ok(Cond::RootWord {
                hash: hash(h)?,
                from,
                dword: number(dword)? as u32,
                min: u32::try_from(min).map_err(|_| format!("`{min}` does not fit a dword"))?,
            })
        }
        ["refused"] => Ok(Cond::Refused { n: number(right)? }),
        _ => Err(format!(
            "unknown condition `{text}` (slow-submission>=<ms>, slow-dispatch:<hash>>=<ms>, \
             root-word:<hash>:<constants word | v<view>>:<dword>>=<value>, refused>=<n>, flat-picture)"
        )),
    }
}

/// The condition that held first.
#[derive(Clone, Debug, PartialEq)]
pub struct Fired {
    pub condition: String,
    /// What was measured (with its unit).
    pub value: String,
    /// The title's frame (presents so far) when it held.
    pub frame: u64,
}

impl Fired {
    pub fn line(&self) -> String {
        format!(
            "recorded because `{}` held at frame {} (value {})",
            self.condition, self.frame, self.value
        )
    }
}

/// The conditions and what they have seen.
#[derive(Default)]
struct Watch {
    conds: Vec<Cond>,
    fired: Option<Fired>,
    /// Pipelines refused this frame, by the reason's text.
    refused: HashSet<String>,
    flat: u32,
}

impl Watch {
    fn hold(&mut self, i: usize, value: String, frame: u64) {
        if self.fired.is_none() {
            self.fired = Some(Fired { condition: self.conds[i].text(), value, frame });
        }
    }

    fn submission(&mut self, ms: f64, frame: u64) {
        for i in 0..self.conds.len() {
            if matches!(self.conds[i], Cond::SlowSubmission { ms: t } if ms >= t) {
                self.hold(i, format!("{ms:.1} ms"), frame);
            }
        }
    }

    fn timed(&mut self, note: &str, ms: f64, frame: u64) {
        for i in 0..self.conds.len() {
            if matches!(&self.conds[i], Cond::SlowDispatch { hash, ms: t } if ms >= *t && note.contains(hash.as_str())) {
                self.hold(i, format!("{ms:.1} ms: {}", note.chars().take(120).collect::<String>()), frame);
            }
        }
    }

    fn wants_root_word(&self, hashes: &[&str]) -> bool {
        self.conds
            .iter()
            .any(|c| matches!(c, Cond::RootWord { hash, .. } if hashes.contains(&hash.as_str())))
    }

    fn root_word(
        &mut self,
        hashes: &[&str],
        constants: &[u32],
        views: &[u64],
        read: &dyn Fn(u64) -> Option<u32>,
        frame: u64,
    ) {
        for i in 0..self.conds.len() {
            let Cond::RootWord { hash, from, dword, min } = &self.conds[i] else { continue };
            if !hashes.contains(&hash.as_str()) {
                continue;
            }
            let base = match from {
                Source::Constants(n) => {
                    let n = *n as usize;
                    match constants.get(n..n + 2) {
                        Some(w) => (u64::from(w[0]) | u64::from(w[1]) << 32) & 0xFFFF_FFFF_FFFF,
                        None => continue,
                    }
                }
                Source::View(n) => match views.get(*n as usize) {
                    Some(&a) => a,
                    None => continue,
                },
            };
            // An address in root constants may be any other number (a count,
            // an offset): only a dword-aligned one is a buffer.
            if base % 4 != 0 {
                continue;
            }
            let at = base + 4 * u64::from(*dword);
            if let Some(v) = read(at).filter(|v| v >= min) {
                let value = format!("{v:#x} ({v}) at {at:#x}");
                self.hold(i, value, frame);
            }
        }
    }

    fn refused(&mut self, why: &str) {
        if self.conds.iter().any(|c| matches!(c, Cond::Refused { .. })) {
            self.refused.insert(why.to_owned());
        }
    }

    /// A frame ends: refused pipelines are counted per frame.
    fn frame(&mut self, frame: u64) {
        let n = self.refused.len() as u64;
        self.refused.clear();
        for i in 0..self.conds.len() {
            if matches!(self.conds[i], Cond::Refused { n: t } if n >= t && t > 0) {
                self.hold(i, format!("{n} refused pipelines"), frame);
            }
        }
    }

    fn picture(&mut self, flat: bool, frame: u64) {
        self.flat = if flat { self.flat + 1 } else { 0 };
        if self.flat >= FLAT_FRAMES {
            for i in 0..self.conds.len() {
                if self.conds[i] == Cond::FlatPicture {
                    self.hold(i, format!("{} frames flat", self.flat), frame);
                }
            }
        }
    }
}

/// Whether the 4x4 grid of pixels read of a presented picture
/// (`crate::capture::black`; one `[r, g, b]` each) is flat: no spread
/// inside the letterbox. Black pixels are the letterbox's bars when four
/// or more others show; without them, the whole grid must show no spread
/// (a black picture is flat).
pub fn flat(pixels: &[[u8; 3]]) -> bool {
    let spread = |p: &[[u8; 3]]| (0..3).any(|c| {
        let (lo, hi) = p.iter().fold((u8::MAX, 0), |(lo, hi), x| (lo.min(x[c]), hi.max(x[c])));
        hi > lo
    });
    let lit: Vec<[u8; 3]> = pixels.iter().copied().filter(|p| p.iter().any(|&c| c >= 8)).collect();
    if lit.len() >= 4 { !spread(&lit) } else { !spread(pixels) }
}

static WATCH: Mutex<Option<Watch>> = Mutex::new(None);
/// Whether conditions are set and none has held yet.
static ON: AtomicBool = AtomicBool::new(false);
static FIRED: AtomicBool = AtomicBool::new(false);

fn watch() -> MutexGuard<'static, Option<Watch>> {
    WATCH.lock().unwrap_or_else(|e| e.into_inner())
}

/// The title's frame now.
fn now() -> u64 {
    crate::queue::presented()
}

/// Runs `f` on the watch while no condition has held; notes the first one.
fn with(f: impl FnOnce(&mut Watch, u64)) {
    if !ON.load(Ordering::Relaxed) {
        return;
    }
    let mut guard = watch();
    let Some(w) = guard.as_mut() else { return };
    f(w, now());
    if let Some(fired) = &w.fired {
        ON.store(false, Ordering::SeqCst);
        FIRED.store(true, Ordering::SeqCst);
        tracing::info!("frame recorder: {}; lists are recorded from now on", fired.line());
    }
}

/// Whether conditions are set and none has held yet.
pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

/// Sets the conditions (the recorder's start).
pub fn set(conds: Vec<Cond>) {
    if conds.is_empty() {
        return;
    }
    for c in &conds {
        tracing::info!("frame recorder: starts on `{}`", c.text());
    }
    *watch() = Some(Watch { conds, ..Watch::default() });
    FIRED.store(false, Ordering::SeqCst);
    ON.store(true, Ordering::SeqCst);
}

/// Whether a condition has held (the recorder arms on it).
pub fn has_fired() -> bool {
    FIRED.load(Ordering::Relaxed)
}

/// The condition that held first, if one has.
pub fn fired() -> Option<Fired> {
    watch().as_ref().and_then(|w| w.fired.clone())
}

/// A host submission took `ms`.
pub fn submission(ms: f64) {
    with(|w, frame| w.submission(ms, frame));
}

/// A command with this note took `ms` on the GPU.
pub fn timed(note: &str, ms: f64) {
    with(|w, frame| w.timed(note, ms, frame));
}

/// Whether a dispatch of a pipeline with these shaders needs
/// [`root_word`] (so the caller reads nothing otherwise).
pub fn wants_root_word(hashes: &[&str]) -> bool {
    ON.load(Ordering::Relaxed) && watch().as_ref().is_some_and(|w| w.wants_root_word(hashes))
}

/// A dispatch of a pipeline with these shaders, with its root constants
/// and root views; `read` gives the dword at a host address.
pub fn root_word(hashes: &[&str], constants: &[u32], views: &[u64], read: &dyn Fn(u64) -> Option<u32>) {
    with(|w, frame| w.root_word(hashes, constants, views, read, frame));
}

/// A draw was dropped because its pipeline was refused, for `why`.
pub fn refused(why: &str) {
    with(|w, _| w.refused(why));
}

/// A frame was presented.
pub fn frame() {
    with(|w, frame| w.frame(frame));
}

/// The presented picture's grid of pixels ([`flat`] judges it).
pub fn picture(pixels: &[[u8; 3]]) {
    let flat = flat(pixels);
    with(|w, frame| w.picture(flat, frame));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch_of(text: &str) -> Watch {
        Watch { conds: parse(text).unwrap(), ..Watch::default() }
    }

    #[test]
    fn conditions_parse_and_print() {
        let all = parse(
            "slow-submission>=250, slow-dispatch:C42A31951201F9A0>=50.5,root-word:c42a31951201f9a0:16:1>=0x100000,\
             root-word:ab:v2:0 >= 7,refused>=3,flat-picture",
        )
        .unwrap();
        assert_eq!(all.len(), 6);
        assert_eq!(all[0], Cond::SlowSubmission { ms: 250.0 });
        assert_eq!(all[1], Cond::SlowDispatch { hash: "c42a31951201f9a0".into(), ms: 50.5 });
        assert_eq!(
            all[2],
            Cond::RootWord { hash: "c42a31951201f9a0".into(), from: Source::Constants(16), dword: 1, min: 0x100000 }
        );
        assert_eq!(all[3], Cond::RootWord { hash: "ab".into(), from: Source::View(2), dword: 0, min: 7 });
        assert_eq!(all[4], Cond::Refused { n: 3 });
        assert_eq!(all[5], Cond::FlatPicture);
        // What is printed parses to the same.
        let text = all.iter().map(Cond::text).collect::<Vec<_>>().join(",");
        assert_eq!(parse(&text).unwrap(), all);
        assert!(parse("").unwrap().is_empty());
        for bad in ["slow-submission", "slow-submission>=x", "nonsense>=1", "root-word:zz:1:1>=1", "root-word:ab:1>=1"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_slow_submission_holds_once_and_the_first_stays() {
        let mut w = watch_of("slow-submission>=100");
        w.submission(99.9, 4);
        assert!(w.fired.is_none());
        w.submission(120.0, 5);
        w.submission(500.0, 6);
        let f = w.fired.unwrap();
        assert_eq!((f.frame, f.condition.as_str(), f.value.as_str()), (5, "slow-submission>=100", "120.0 ms"));
    }

    #[test]
    fn a_slow_dispatch_names_its_program() {
        let mut w = watch_of("slow-dispatch:c42a>=50");
        w.timed("dispatch [compute 0123] \"dispatch 1x1x1\"", 900.0, 1);
        w.timed("dispatch [compute c42a] \"dispatch 128x1x1\"", 49.0, 2);
        assert!(w.fired.is_none());
        w.timed("dispatch [compute c42a] \"dispatch 128x1x1\"", 60.0, 3);
        assert_eq!(w.fired.unwrap().frame, 3);
    }

    #[test]
    fn a_root_word_is_read_through_constants_or_a_view() {
        let heap = |at: u64| -> Option<u32> {
            // A header at 0x9694df800: [format, size].
            match at {
                0x9_694d_f800 => Some(0x8004_0006),
                0x9_694d_f804 => Some(0x0380_1e07),
                _ => None,
            }
        };
        let mut constants = vec![0u32; 20];
        constants[16] = 0x694d_f800;
        constants[17] = 9;
        let hashes = ["c42a31951201f9a0"];
        let mut w = watch_of("root-word:c42a31951201f9a0:16:1>=0x100000");
        assert!(w.wants_root_word(&hashes) && !w.wants_root_word(&["other"]));
        // Another program, a constants run too short, the wrong dword.
        w.root_word(&["other"], &constants, &[], &heap, 1);
        w.root_word(&hashes, &constants[..17], &[], &heap, 1);
        let mut small = watch_of("root-word:c42a31951201f9a0:16:0>=0x90000000");
        small.root_word(&hashes, &constants, &[], &heap, 1);
        assert!(w.fired.is_none() && small.fired.is_none());
        w.root_word(&hashes, &constants, &[], &heap, 7);
        let f = w.fired.unwrap();
        assert_eq!(f.frame, 7);
        assert!(f.value.contains("0x3801e07") && f.value.contains("0x9694df804"), "{}", f.value);
        // An address that is no dword's is not a buffer.
        constants[16] += 2;
        let mut odd = watch_of("root-word:c42a31951201f9a0:16:1>=0x100000");
        odd.root_word(&hashes, &constants, &[], &|_| Some(u32::MAX), 1);
        assert!(odd.fired.is_none());
        // By view.
        let mut v = watch_of("root-word:c42a31951201f9a0:v1:0>=0x80000000");
        v.root_word(&hashes, &[], &[0x1000, 0x9_694d_f800], &heap, 2);
        assert!(v.fired.is_some());
    }

    #[test]
    fn refused_pipelines_are_counted_by_frame() {
        let mut w = watch_of("refused>=2");
        w.refused("refused ps a");
        w.refused("refused ps a");
        w.frame(1);
        assert!(w.fired.is_none(), "one pipeline, many draws; and the count restarts");
        w.refused("refused ps b");
        w.frame(2);
        assert!(w.fired.is_none());
        w.refused("refused ps a");
        w.refused("refused ps b");
        w.frame(3);
        assert_eq!(w.fired.unwrap().value, "2 refused pipelines");
    }

    #[test]
    fn a_picture_is_flat_inside_its_letterbox_for_three_frames() {
        let white = [[255u8; 3]; 16];
        assert!(flat(&white));
        assert!(flat(&[[0u8; 3]; 16]), "black is flat");
        let mut boxed = white;
        boxed[..4].fill([0; 3]);
        assert!(flat(&boxed), "bars do not count");
        let mut seen = white;
        seen[7] = [250, 255, 255];
        assert!(!flat(&seen));
        let mut spot = [[0u8; 3]; 16];
        spot[5] = [255; 3];
        assert!(!flat(&spot), "one lit pixel in the dark is a picture");
        let mut w = watch_of("flat-picture");
        w.picture(true, 1);
        w.picture(true, 2);
        w.picture(false, 3);
        w.picture(true, 4);
        w.picture(true, 5);
        assert!(w.fired.is_none());
        w.picture(true, 6);
        assert_eq!(w.fired.unwrap().frame, 6);
    }
}
