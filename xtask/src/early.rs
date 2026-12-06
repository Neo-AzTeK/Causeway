//! Ends a smoke run that can no longer answer. A run costs 5 minutes of the
//! one GPU, and some runs are broken from a point on: the world draws a
//! flat picture, every pipeline is refused, or the device is gone. Playing
//! those out costs every other session its turn. The checks read the growing
//! log (`Log`) and the saved frames; `--no-early-stop` turns them off.

use std::path::{Path, PathBuf};

use crate::report::{Log, Stop};

/// World frames in a row the picture inside the letterbox may have no spread
/// (`--flat-frames`).
pub const FLAT_FRAMES: u64 = 20;
/// The first world frames are skipped: the title fades in from a flat
/// picture there.
pub const FADE_FRAMES: u64 = 20;
/// Refused draws per frame that count as many, however low the level before
/// the world was.
pub const REFUSED_FLOOR: f64 = 50.0;
/// How many times the run's own level before the world refusals must exceed.
pub const REFUSED_FACTOR: f64 = 10.0;
/// For how long they must (seconds).
pub const REFUSED_SECONDS: f64 = 30.0;

/// The checks and what they have seen of the log so far.
pub struct Early {
    flat_frames: u64,
    /// Saved world frames judged, and the first and last frame number of
    /// the run of flat ones that ends the last judged.
    judged: usize,
    flat_run: Option<(u64, u64)>,
}

impl Early {
    pub fn new(flat_frames: u64) -> Early {
        Early { flat_frames, judged: 0, flat_run: None }
    }

    /// Whether the run is over, and why. `flat` says whether the picture
    /// inside the letterbox of a saved frame is one color (`None`: cannot be
    /// read, yet).
    pub fn look(&mut self, log: &Log, flat: impl Fn(&Path) -> Option<bool>) -> Option<Stop> {
        if log.device_removed() {
            return Some(Stop::Removed);
        }
        if refusals_stuck(&log.refused_series()) {
            return Some(Stop::Refusals);
        }
        let frames = log.world_frames();
        self.flat(log.world_first_frame(), &frames, flat).then_some(Stop::Flat)
    }

    fn flat(
        &mut self,
        world: Option<u64>,
        frames: &[PathBuf],
        flat: impl Fn(&Path) -> Option<bool>,
    ) -> bool {
        let Some(world) = world else { return false };
        for path in frames.iter().skip(self.judged) {
            let Some(n) = frame_number(path) else {
                self.judged += 1;
                continue;
            };
            // A fade: neither flat nor not.
            if n < world + FADE_FRAMES {
                self.judged += 1;
                continue;
            }
            match flat(path) {
                // Not written whole yet: asked again at the next look.
                None => return false,
                Some(true) => {
                    let first = self.flat_run.map_or(n, |(first, _)| first);
                    self.flat_run = Some((first, n));
                }
                Some(false) => self.flat_run = None,
            }
            self.judged += 1;
        }
        self.flat_run.is_some_and(|(first, last)| last - first >= self.flat_frames)
    }
}

/// `frame-<n>.png`'s number.
fn frame_number(path: &Path) -> Option<u64> {
    path.file_name()?.to_str()?.strip_prefix("frame-")?.strip_suffix(".png")?.parse().ok()
}

/// Whether refusals per frame in the world have been `REFUSED_FACTOR` times
/// the run's own level before it (or `REFUSED_FLOOR`, if that is more) for
/// `REFUSED_SECONDS` up to the last look. `series`: when a look at the drops
/// was logged (Unix time), whether it was in the world, draws refused per
/// frame.
pub fn refusals_stuck(series: &[(f64, bool, f64)]) -> bool {
    let before: Vec<f64> = series.iter().filter(|s| !s.1).map(|s| s.2).collect();
    let level = if before.is_empty() { 0.0 } else { before.iter().sum::<f64>() / before.len() as f64 };
    let limit = (level * REFUSED_FACTOR).max(REFUSED_FLOOR);
    let mut over = series.iter().rev().filter(|s| s.1).take_while(|s| s.2 > limit);
    let last = over.next();
    let first = over.last().or(last);
    first.zip(last).is_some_and(|(first, last)| last.0 - first.0 >= REFUSED_SECONDS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(numbers: &[u64]) -> Vec<PathBuf> {
        numbers.iter().map(|n| PathBuf::from(format!("frames/frame-{n}.png"))).collect()
    }

    #[test]
    fn a_flat_picture_for_twenty_world_frames_in_a_row_ends_the_run() {
        let mut early = Early::new(FLAT_FRAMES);
        let all_flat = |_: &Path| Some(true);
        // 3 captures 10 frames apart: 20 frames.
        assert!(!early.flat(Some(1000), &frames(&[1050, 1060]), all_flat));
        assert!(early.flat(Some(1000), &frames(&[1050, 1060, 1070]), all_flat));
    }

    #[test]
    fn a_picture_with_spread_resets_the_run() {
        let mut early = Early::new(FLAT_FRAMES);
        let by_frame = |p: &Path| Some(frame_number(p) != Some(1060));
        assert!(!early.flat(Some(1000), &frames(&[1050, 1060, 1070, 1080]), by_frame));
        assert!(early.flat(Some(1000), &frames(&[1050, 1060, 1070, 1080, 1090, 1100]), by_frame));
    }

    #[test]
    fn the_fade_in_and_a_world_not_reached_are_not_judged() {
        let all_flat = |_: &Path| Some(true);
        let mut early = Early::new(FLAT_FRAMES);
        assert!(!early.flat(Some(1000), &frames(&[1000, 1005, 1010, 1015]), all_flat));
        assert!(!Early::new(FLAT_FRAMES).flat(None, &frames(&[1, 11, 21, 31]), all_flat));
    }

    #[test]
    fn a_frame_not_readable_yet_is_asked_again() {
        let mut early = Early::new(FLAT_FRAMES);
        let unreadable = |_: &Path| None;
        assert!(!early.flat(Some(0), &frames(&[100, 110, 120]), unreadable));
        assert_eq!(early.judged, 0);
        assert!(early.flat(Some(0), &frames(&[100, 110, 120]), |_| Some(true)));
    }

    fn series(world: &[(f64, f64)]) -> Vec<(f64, bool, f64)> {
        let mut all = vec![(0.0, false, 2.0), (5.0, false, 4.0)];
        all.extend(world.iter().map(|&(at, n)| (at, true, n)));
        all
    }

    #[test]
    fn refusals_far_above_the_level_before_the_world_for_30_s_end_the_run() {
        let flood = series(&[(10.0, 2647.0), (20.0, 2647.0), (30.0, 2647.0), (40.0, 2647.0)]);
        assert!(refusals_stuck(&flood));
        assert!(!refusals_stuck(&flood[..4]), "20 s of them");
    }

    #[test]
    fn a_world_that_refuses_what_the_menus_did_runs_on() {
        // Level 3 before: the limit is the floor of 50.
        let calm = series(&[(10.0, 40.0), (20.0, 40.0), (30.0, 40.0), (40.0, 40.0)]);
        assert!(!refusals_stuck(&calm));
        // A level of 100 before the world: 10x is 1000.
        let high = [(0.0, false, 100.0), (10.0, true, 900.0), (20.0, true, 900.0), (50.0, true, 900.0)];
        assert!(!refusals_stuck(&high));
    }

    #[test]
    fn a_dip_ends_the_stretch_that_counted() {
        let dip = series(&[(10.0, 900.0), (20.0, 900.0), (30.0, 1.0), (40.0, 900.0), (50.0, 900.0)]);
        assert!(!refusals_stuck(&dip));
    }

    #[test]
    fn a_removed_device_ends_the_run_at_once() {
        let log = Log::parse(
            "2026-01-01T00:00:00Z ERROR victory_gpu::host: host: host GPU device removed after a submission\n",
        );
        assert_eq!(Early::new(FLAT_FRAMES).look(&log, |_| None), Some(Stop::Removed));
        assert_eq!(Early::new(FLAT_FRAMES).look(&Log::default(), |_| None), None);
    }
}
