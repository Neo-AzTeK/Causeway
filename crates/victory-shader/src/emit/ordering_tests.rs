//! [`super::ordering`] on small GFX10 programs.

use super::ordering::after_writes;
use crate::ir;

/// `buffer_load_dword v0, off, s[0:3], 0`, and with glc.
const LOAD: [u32; 2] = [0xE030_0000, 0x8000_0000];
const LOAD_GLC: [u32; 2] = [0xE030_4000, 0x8000_0000];
/// `buffer_store_dword v0, off, s[0:3], 0`.
const STORE: [u32; 2] = [0xE070_0000, 0x8000_0000];
/// `buffer_atomic_add v0, off, s[0:3], 0`.
const ATOMIC: [u32; 2] = [0xE0C8_0000, 0x8000_0000];
const GL0_INV: [u32; 2] = [0xE1C4_0000, 0];
const GL1_INV: [u32; 2] = [0xE1C8_0000, 0];
const BARRIER: [u32; 1] = [0xBF8A_0000];
/// `ds_add_u32 v0, v0`, `ds_write_b32 v0, v0`, `ds_read_b32 v0, v0`.
const DS_ADD: [u32; 2] = [0xD800_0000, 0];
const DS_WRITE: [u32; 2] = [0xD834_0000, 0];
const DS_READ: [u32; 2] = [0xD8D8_0000, 0];
const S_ENDPGM: [u32; 1] = [0xBF81_0000];

/// `s_cbranch_scc1` by `words` from its end.
const fn branch(words: i16) -> [u32; 1] {
    [0xBF85_0000 | words as u16 as u32]
}

/// For each buffer load, in code order: whether it may come after a write.
fn loads(parts: &[&[u32]]) -> Vec<bool> {
    let code: Vec<u8> = parts.concat().iter().flat_map(|w| w.to_le_bytes()).collect();
    let p = ir::build(&code, false, 1).expect("ir::build");
    let after = after_writes(&p.blocks);
    let mut all: Vec<(usize, bool)> = Vec::new();
    for (b, block) in p.blocks.iter().enumerate() {
        for (i, inst) in block.insts.iter().enumerate() {
            if inst.name() == "buffer_load_dword" {
                all.push((inst.machine.offset, after[b] <= i));
            }
        }
    }
    all.sort_unstable();
    all.into_iter().map(|(_, after)| after).collect()
}

#[test]
fn a_load_follows_what_comes_before_it() {
    assert_eq!(loads(&[&LOAD, &LOAD, &S_ENDPGM]), [false, false]);
    for (what, first) in [
        ("store", &STORE[..]),
        ("atomic", &ATOMIC),
        ("barrier", &BARRIER),
        ("gl0 invalidation", &GL0_INV),
        ("gl1 invalidation", &GL1_INV),
        ("LDS atomic", &DS_ADD),
    ] {
        assert_eq!(loads(&[&LOAD, first, &LOAD, &S_ENDPGM]), [false, true], "{what}");
    }
    for (what, first) in [("LDS write", &DS_WRITE), ("LDS read", &DS_READ)] {
        assert_eq!(loads(&[first, &LOAD, &S_ENDPGM]), [false], "{what}");
    }
    // A load past the caches tells of other lanes' writes.
    assert_eq!(loads(&[&LOAD_GLC, &LOAD, &S_ENDPGM]), [false, true]);
}

#[test]
fn a_load_follows_writes_on_any_path_to_it() {
    // Both sides of a branch: the store's side is before the join, not
    // before the load that comes first.
    assert_eq!(
        loads(&[&LOAD, &branch(2), &STORE, &LOAD, &S_ENDPGM]),
        [false, true]
    );
    // A store two joins before the last load.
    assert_eq!(
        loads(&[&STORE, &branch(2), &LOAD, &LOAD, &branch(2), &LOAD, &LOAD, &S_ENDPGM]),
        [true; 4]
    );
    // A store after the load, in the same loop: the next pass's load follows
    // it; a load after the loop too, one before the loop does not.
    assert_eq!(
        loads(&[&LOAD, &LOAD, &STORE, &branch(-5), &LOAD, &S_ENDPGM]),
        [false, true, true]
    );
    // A store after the loop orders nothing in it.
    assert_eq!(
        loads(&[&LOAD, &LOAD, &branch(-3), &STORE, &S_ENDPGM]),
        [false, false]
    );
}
