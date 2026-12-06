//! `VICTORY_RECORD_WHEN=slow-submission`: nothing is captured while
//! submissions are quick; the frame after a slow one is, and `notes.txt`
//! says which condition held and with what value.
#![cfg(all(windows, feature = "diagnostics"))]

mod when_common;

use victory_gpu::replay::record;
use victory_gpu::replay::when;

#[test]
fn a_slow_submission_starts_the_capture() {
    let Some(folder) = when_common::run("refused>=3, slow-submission>=100", |scene| {
        for n in 0..3 {
            scene.frame(n);
            when::submission(12.0 + f64::from(n));
        }
        assert_eq!(record::finished(), None, "quick submissions record nothing");
        assert!(!when::has_fired());
        when::submission(250.5);
        assert!(when::has_fired());
        // Lists are recorded from the next present, and the frame after
        // two of them is captured.
        for n in 3..12 {
            scene.frame(n);
            when::submission(9.0);
        }
    }) else {
        return;
    };
    assert_eq!(record::finished(), Some(folder.clone()), "see {}", folder.display());
    let notes = std::fs::read_to_string(folder.join("notes.txt")).unwrap();
    let first = notes.lines().next().unwrap();
    assert!(first.contains("`slow-submission>=100`") && first.contains("250.5 ms"), "{notes}");
    let fired = when::fired().unwrap();
    assert_eq!(fired.value, "250.5 ms", "the first one stays");
}
