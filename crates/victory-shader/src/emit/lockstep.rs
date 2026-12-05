//! Barriers for groups of one console wave.
//!
//! A wave runs in lockstep: all its lanes are done with one LDS instruction
//! before any starts the next. Where a group is one wave of 64, the console
//! compiler therefore leaves barriers out of code that needs them, and a host
//! that runs the group as two waves of 32 has to have them back.
//!
//! [`barriers`] says where: between LDS accesses whose order matters, in
//! blocks every lane runs exactly once (a barrier some lane does not reach
//! hangs the host). Code between two such blocks (branches, loops) gets none,
//! so its accesses must not depend on one another's order.
// shortcut: a loop's passes are never kept in step, so a program that
// exchanges values through LDS in a loop has no placement; branches that all
// lanes take alike could hold barriers.

use crate::gfx10::Fields;
use crate::ir::{self, Block, Inst};

/// An LDS access, by what its order against others matters to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Access<'a> {
    Read,
    /// An atomic that returns nothing: the same ones commute.
    Atomic(&'a str),
    Write,
}

impl Access<'_> {
    /// Whether lanes may run `self` and `other` in either order.
    fn commutes(self, other: Self) -> bool {
        self == other && self != Access::Write
    }
}

fn access(inst: &Inst) -> Option<Access<'_>> {
    let Fields::Ds { gds: false, .. } = inst.fields else {
        return None;
    };
    let name = inst.name();
    Some(match name {
        "ds_swizzle_b32" => return None,
        _ if name.contains("permute") => return None,
        _ if name.starts_with("ds_read") => Access::Read,
        // A compare with what is there, or an exchange, shows the order.
        _ if name.starts_with("ds_write")
            || name.contains("_rtn")
            || name.contains("cmpst")
            || name.contains("xchg") =>
        {
            Access::Write
        }
        _ => Access::Atomic(name),
    })
}

/// Blocks reachable from `from`'s successors, not through `without`.
fn reach(blocks: &[Block], from: usize, without: Option<usize>) -> Vec<bool> {
    let mut seen = vec![false; blocks.len()];
    let mut todo = blocks[from].exit.successors();
    while let Some(b) = todo.pop() {
        if Some(b) != without && !std::mem::replace(&mut seen[b], true) {
            todo.extend(blocks[b].exit.successors());
        }
    }
    seen
}

/// Whether block `b` is on a loop.
pub(super) fn looped(blocks: &[Block], b: usize) -> bool {
    reach(blocks, b, None)[b]
}

/// Whether each block is on a loop ([`looped`] for all of them at once): in
/// a strongly connected component of more than one block, or its own
/// successor.
pub(super) fn loops(blocks: &[Block]) -> Vec<bool> {
    let n = blocks.len();
    let succs: Vec<Vec<usize>> = blocks.iter().map(|b| b.exit.successors()).collect();
    // Tarjan's components, walked with an explicit stack: programs have
    // thousands of blocks.
    let mut index = vec![usize::MAX; n];
    let mut low = vec![0; n];
    let mut on_stack = vec![false; n];
    let mut stack = Vec::new();
    let mut looped = vec![false; n];
    let mut next = 0;
    for root in 0..n {
        if index[root] != usize::MAX {
            continue;
        }
        index[root] = next;
        low[root] = next;
        next += 1;
        stack.push(root);
        on_stack[root] = true;
        // A block and how many of its successors are done.
        let mut work = vec![(root, 0)];
        while let Some(top) = work.last_mut() {
            let (v, k) = *top;
            if let Some(&w) = succs[v].get(k) {
                top.1 += 1;
                if index[w] == usize::MAX {
                    index[w] = next;
                    low[w] = next;
                    next += 1;
                    stack.push(w);
                    on_stack[w] = true;
                    work.push((w, 0));
                } else if on_stack[w] {
                    low[v] = low[v].min(index[w]);
                }
                continue;
            }
            work.pop();
            if let Some(&(u, _)) = work.last() {
                low[u] = low[u].min(low[v]);
            }
            if low[v] == index[v] {
                let mut component = Vec::new();
                while let Some(w) = stack.pop() {
                    on_stack[w] = false;
                    component.push(w);
                    if w == v {
                        break;
                    }
                }
                if component.len() > 1 || succs[v].contains(&v) {
                    for w in component {
                        looped[w] = true;
                    }
                }
            }
        }
    }
    looped
}

/// Whether each block is on every path from the entry to an end: the
/// dominators of one end put after every block without successors. With no
/// end reached, every block (no path misses it).
fn on_every_path(blocks: &[Block]) -> Vec<bool> {
    let n = blocks.len();
    if n == 0 {
        return Vec::new();
    }
    let end = n;
    let succs: Vec<Vec<usize>> = blocks
        .iter()
        .map(|b| match b.exit.successors() {
            s if s.is_empty() => vec![end],
            s => s,
        })
        .chain(std::iter::once(Vec::new()))
        .collect();
    let mut seen = vec![false; n + 1];
    let mut post = Vec::with_capacity(n + 1);
    seen[0] = true;
    let mut work = vec![(0, 0)];
    while let Some(top) = work.last_mut() {
        let (v, k) = *top;
        if let Some(&w) = succs[v].get(k) {
            top.1 += 1;
            if !std::mem::replace(&mut seen[w], true) {
                work.push((w, 0));
            }
        } else {
            post.push(v);
            work.pop();
        }
    }
    if !seen[end] {
        return vec![true; n];
    }
    let order: Vec<usize> = post.into_iter().rev().collect();
    let mut rank = vec![usize::MAX; n + 1];
    for (r, &v) in order.iter().enumerate() {
        rank[v] = r;
    }
    let mut preds = vec![Vec::new(); n + 1];
    for &v in &order {
        for &w in &succs[v] {
            preds[w].push(v);
        }
    }
    // Cooper, Harvey and Kennedy's dominators, as `ir::idoms`.
    let mut idom = vec![usize::MAX; n + 1];
    idom[0] = 0;
    let intersect = |idom: &[usize], mut a: usize, mut b: usize| {
        while a != b {
            while rank[a] > rank[b] {
                a = idom[a];
            }
            while rank[b] > rank[a] {
                b = idom[b];
            }
        }
        a
    };
    let mut changed = true;
    while changed {
        changed = false;
        for &v in &order[1..] {
            let mut new = usize::MAX;
            for &q in preds[v].iter().filter(|&&q| idom[q] != usize::MAX) {
                new = if new == usize::MAX {
                    q
                } else {
                    intersect(&idom, q, new)
                };
            }
            if idom[v] != new {
                idom[v] = new;
                changed = true;
            }
        }
    }
    let mut on = vec![false; n];
    let mut d = idom[end];
    loop {
        on[d] = true;
        if d == 0 {
            break;
        }
        d = idom[d];
    }
    on
}

/// Blocks every lane runs exactly once: on every path to an end, and on no
/// loop. A barrier there is reached by every lane.
pub(super) fn common(blocks: &[Block]) -> Vec<bool> {
    let every = on_every_path(blocks);
    let loops = loops(blocks);
    every.iter().zip(&loops).map(|(&e, &l)| e && !l).collect()
}
/// [`barriers`] where both host waves take every branch together, so a
/// barrier may stand anywhere: before a block's first LDS access (whatever
/// ran before it, an earlier pass of a loop included) and between those in
/// the block that do not commute.
pub(super) fn every_block(blocks: &[Block]) -> Vec<(usize, usize)> {
    let mut at = Vec::new();
    for (b, block) in blocks.iter().enumerate() {
        let mut since: Vec<Access> = Vec::new();
        for (i, inst) in block.insts.iter().enumerate() {
            let Some(a) = access(inst) else { continue };
            if since.is_empty() || !since.iter().all(|&s| s.commutes(a)) {
                at.push((b, i));
                since.clear();
            }
            since.push(a);
        }
    }
    at
}

/// Where barriers go, as (block, the instruction they precede; its count of
/// instructions: the block's end). None if barriers cannot keep the order.
pub(super) fn barriers(blocks: &[Block]) -> Option<Vec<(usize, usize)>> {
    let order = ir::reverse_postorder(blocks);
    let in_loop = loops(blocks);
    let common = common(blocks);
    let mut at = Vec::new();
    // Accesses since the last barrier, all of which commute.
    let mut since: Vec<Access> = Vec::new();
    // Where a barrier before the blocks between two common ones goes.
    let mut last = None;
    let commute = |since: &[Access], a: Access| since.iter().all(|&s| s.commutes(a));
    let mut k = 0;
    while k < order.len() {
        let b = order[k];
        if common[b] {
            for (i, inst) in blocks[b].insts.iter().enumerate() {
                if let Some(a) = access(inst) {
                    if !commute(&since, a) {
                        at.push((b, i));
                        since.clear();
                    }
                    since.push(a);
                }
            }
            last = Some((b, blocks[b].insts.len()));
            k += 1;
            continue;
        }
        // Reverse postorder lists every block between two common ones
        // between them.
        let mut between = Vec::new();
        let mut again = false;
        while k < order.len() && !common[order[k]] {
            let before = between.len();
            between.extend(blocks[order[k]].insts.iter().filter_map(access));
            again |= in_loop[order[k]] && between.len() > before;
            k += 1;
        }
        let Some(&first) = between.first() else {
            continue;
        };
        // One write alone has no order, unless a loop repeats it.
        let alone = between.len() == 1 && !again;
        if !alone && !between.iter().all(|&a| first.commutes(a)) {
            return None;
        }
        if !commute(&since, first) {
            at.push(last?);
            since.clear();
        }
        since.push(first);
    }
    Some(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENDPGM: u32 = 0xBF81_0000;
    const WRITE: [u32; 2] = [0xD834_0000, 0x0000_0100]; // ds_write_b32 v0, v1
    const READ: [u32; 2] = [0xD8D8_0000, 0x0200_0000]; // ds_read_b32 v2, v0
    const MIN: [u32; 2] = [0xD814_0000, 0x0000_0100]; // ds_min_i32 v0, v1

    /// [`common`] as one walk per block: what the linear form must match.
    fn common_by_walks(blocks: &[Block]) -> Vec<bool> {
        let ends = |b: usize| blocks[b].exit.successors().is_empty();
        (0..blocks.len())
            .map(|b| {
                let on_every_path = b == 0 || {
                    let around = reach(blocks, 0, Some(b));
                    !ends(0) && !(0..blocks.len()).any(|e| around[e] && ends(e))
                };
                on_every_path && !looped(blocks, b)
            })
            .collect()
    }

    fn graph(exits: &[ir::Exit]) -> Vec<Block> {
        exits
            .iter()
            .map(|&exit| Block {
                offset: 0,
                preds: Vec::new(),
                phis: Vec::new(),
                insts: Vec::new(),
                store_waits: Vec::new(),
                exit,
            })
            .collect()
    }

    #[test]
    fn common_blocks_match_one_walk_per_block() {
        // Graphs from a fixed pseudo-random sequence: loops, unreachable
        // blocks, ends and indirect exits, entries that loop or end.
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = |m: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % m as u64) as usize
        };
        for _ in 0..4000 {
            let n = 1 + next(12);
            let exits: Vec<ir::Exit> = (0..n)
                .map(|_| match next(6) {
                    0 => ir::Exit::End,
                    1 => ir::Exit::Indirect,
                    2 | 3 => ir::Exit::Jump(next(n)),
                    _ => ir::Exit::Branch {
                        taken: next(n),
                        not_taken: next(n),
                    },
                })
                .collect();
            let blocks = graph(&exits);
            assert_eq!(common(&blocks), common_by_walks(&blocks), "{exits:?}");
            let walked: Vec<bool> = (0..n).map(|b| looped(&blocks, b)).collect();
            assert_eq!(loops(&blocks), walked, "{exits:?}");
        }
    }

    fn placed(words: &[u32]) -> Option<Vec<(usize, usize)>> {
        let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        barriers(&ir::build(&code, true, 256).unwrap().blocks)
    }

    #[test]
    fn reads_wait_for_writes_and_writes_for_reads() {
        let words = [&WRITE[..], &READ, &READ, &WRITE, &[ENDPGM]].concat();
        assert_eq!(placed(&words), Some(vec![(0, 1), (0, 3)]));
        let words = [&READ[..], &READ, &[ENDPGM]].concat();
        assert_eq!(placed(&words), Some(vec![]));
        // The same atomics commute; a write does not with another.
        let words = [&MIN[..], &MIN, &WRITE, &WRITE, &[ENDPGM]].concat();
        assert_eq!(placed(&words), Some(vec![(0, 2), (0, 3)]));
    }

    #[test]
    fn a_branch_waits_before_it() {
        // Lanes that take the branch skip the read: the barrier precedes it.
        let words = [
            &WRITE[..],
            &[0xBF86_0002], // s_cbranch_vccz -> the end
            &READ,
            &[ENDPGM],
        ]
        .concat();
        let at = placed(&words).unwrap();
        assert_eq!(at.len(), 1);
        assert_eq!(at[0].0, 0);
    }

    #[test]
    fn an_exchange_inside_a_branch_or_loop_has_no_placement() {
        let branch = [&[0xBF86_0004][..], &WRITE, &READ, &[ENDPGM]].concat();
        assert_eq!(placed(&branch), None);
        // One write alone in the branch is fine.
        let write = [&[0xBF86_0002][..], &WRITE, &READ, &[ENDPGM]].concat();
        assert_eq!(placed(&write).map(|at| at.len()), Some(1));
        // s_cbranch_vccz back to the write.
        let looped = [&[0xBF80_0000][..], &WRITE, &[0xBF86_FFFD], &[ENDPGM]].concat();
        assert_eq!(placed(&looped), None);
        // A loop that only reads is fine.
        let reads = [&[0xBF80_0000][..], &WRITE, &READ, &[0xBF86_FFFD], &[ENDPGM]].concat();
        assert!(placed(&reads).is_some());
    }
}
