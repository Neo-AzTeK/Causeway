//! The `VICTORY_*` on/off switches (`VICTORY_D3D12_DEBUG=1` and its siblings).

use std::ffi::OsStr;

/// Whether a switch's value turns it on: it is set, and is not `0`.
///
/// `0` is off so that `VICTORY_D3D12_WARP=0` (typed to switch it off, or left
/// over from comparing two runs) does not select the software adapter. Every
/// other value, the empty one too, is on.
fn value_is_on(value: Option<&OsStr>) -> bool {
    value.is_some_and(|v| v != "0")
}

/// Whether the environment variable `name` switches something on.
pub(crate) fn on(name: &str) -> bool {
    value_is_on(std::env::var_os(name).as_deref())
}

/// Whether speed change `name` is in use: on unless `VICTORY_OFF` lists it
/// (comma separated), so that each new change can be compared with the old
/// path on one build.
pub(crate) fn kept(name: &str) -> bool {
    static OFF: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    let off = OFF.get_or_init(|| off_list(std::env::var("VICTORY_OFF").ok().as_deref()));
    if off.iter().any(|o| o == name) {
        return false;
    }
    !(alternated() == Some(name) && ALTERNATE_OFF.load(std::sync::atomic::Ordering::Relaxed))
}

/// Frames of one block of `VICTORY_ALTERNATE`: the change is in use for a
/// block, then not for one, and so on.
pub(crate) const ALTERNATE_BLOCK: u64 = 6;
/// Frames at a block's start left out of its side's measure: the GPU work
/// of the block before is still being waited for.
pub(crate) const ALTERNATE_SETTLE: u64 = 2;

/// Whether the alternated change is out of use now.
static ALTERNATE_OFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `VICTORY_ALTERNATE=<name>`: speed change `name` ([`kept`]) is in use
/// and out of use by turns of [`ALTERNATE_BLOCK`] frames in one run, so
/// that both sides play the same scenes (runs apart differ by more than a
/// change's worth). Only a change read where it is used, not kept from the
/// first read, alternates.
pub(crate) fn alternated() -> Option<&'static str> {
    static NAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    NAME.get_or_init(|| std::env::var("VICTORY_ALTERNATE").ok().filter(|s| !s.is_empty())).as_deref()
}

/// The side frame `frame` (counted from 0) of an alternating run belongs
/// to, `true` for the change in use, and whether it is measured (past
/// its block's first [`ALTERNATE_SETTLE`]).
pub(crate) fn alternate_side(frame: u64) -> (bool, bool) {
    ((frame / ALTERNATE_BLOCK).is_multiple_of(2), frame % ALTERNATE_BLOCK >= ALTERNATE_SETTLE)
}

/// Starts frame `frame` of an alternating run on its side.
pub(crate) fn alternate_start(frame: u64) {
    ALTERNATE_OFF.store(!alternate_side(frame).0, std::sync::atomic::Ordering::Relaxed);
}

fn off_list(value: Option<&str>) -> Vec<String> {
    value
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::value_is_on;

    #[test]
    fn alternating_blocks_take_turns_and_settle() {
        let sides: Vec<(bool, bool)> = (0..2 * super::ALTERNATE_BLOCK).map(super::alternate_side).collect();
        let b = super::ALTERNATE_BLOCK as usize;
        let s = super::ALTERNATE_SETTLE as usize;
        assert!(sides[..b].iter().all(|x| x.0) && sides[b..].iter().all(|x| !x.0));
        assert!(!sides[0].1 && !sides[s - 1].1 && sides[s].1 && !sides[b].1 && sides[b + s].1);
    }

    #[test]
    fn off_lists_names() {
        assert_eq!(super::off_list(Some(" a1, a2,,")), ["a1", "a2"]);
        assert!(super::off_list(None).is_empty());
    }
    use std::ffi::OsStr;

    #[test]
    fn unset_is_off() {
        assert!(!value_is_on(None));
    }

    #[test]
    fn zero_is_off() {
        assert!(!value_is_on(Some(OsStr::new("0"))));
    }

    #[test]
    fn one_is_on() {
        assert!(value_is_on(Some(OsStr::new("1"))));
    }

    #[test]
    fn other_values_keep_their_old_meaning() {
        // Documented as `=1`; only `0` is off.
        for value in ["", "true", "yes", "2", "00", " 0", "0 "] {
            assert!(value_is_on(Some(OsStr::new(value))), "{value:?}");
        }
    }
}
