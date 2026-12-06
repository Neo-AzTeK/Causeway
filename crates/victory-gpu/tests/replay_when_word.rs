//! `VICTORY_RECORD_WHEN=root-word`: a dispatch whose header word (read
//! through the address in its root constants, from a host copy) is small
//! records nothing; a garbage size does, and `notes.txt` names it.
#![cfg(all(windows, feature = "diagnostics"))]

mod when_common;

use victory_gpu::replay::record;
use victory_gpu::replay::when;

#[test]
fn a_garbage_size_word_starts_the_capture() {
    let program = ["c42a31951201f9a0"];
    // The header the copy program reads: [format, size].
    let header = |size: u32| {
        move |at: u64| match at {
            0x9_694d_f800 => Some(0x8004_0006),
            0x9_694d_f804 => Some(size),
            _ => None,
        }
    };
    let mut constants = vec![0u32; 20];
    constants[16] = 0x694d_f800;
    constants[17] = 9;
    let Some(folder) = when_common::run("root-word:C42A31951201F9A0:16:1>=0x100000", |scene| {
        for n in 0..3 {
            scene.frame(n);
            // A healthy size (0x4fd), and a program that is not asked for.
            when::root_word(&program, &constants, &[], &header(0x4fd));
            when::root_word(&["0123"], &constants, &[], &header(0x3801e07));
        }
        assert!(!when::has_fired() && record::finished().is_none());
        assert!(when::wants_root_word(&program) && !when::wants_root_word(&["0123"]));
        when::root_word(&program, &constants, &[], &header(0x3801e07));
        assert!(when::has_fired());
        assert!(!when::wants_root_word(&program), "nothing is read once it held");
        for n in 3..12 {
            scene.frame(n);
        }
    }) else {
        return;
    };
    assert_eq!(record::finished(), Some(folder.clone()), "see {}", folder.display());
    let notes = std::fs::read_to_string(folder.join("notes.txt")).unwrap();
    let first = notes.lines().next().unwrap();
    assert!(
        first.contains("root-word:c42a31951201f9a0:16:1>=0x100000") && first.contains("0x3801e07"),
        "{notes}"
    );
}
