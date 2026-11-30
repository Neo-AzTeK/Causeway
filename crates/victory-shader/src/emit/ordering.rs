//! Which loads may have to see writes made in the same dispatch or draw.
//!
//! D3D12 promises a load what was written before it only through a UAV, but
//! hosts can be many times slower at such loads (their caches may hold
//! nothing for them, and a host copy may be in system memory). A load needs
//! one only where something before it can put it after a write: the lane's
//! own store, or what tells it of another lane's store (an atomic, a barrier,
//! a load past the caches, an invalidation of them). Before any of these the
//! console orders a load after no write either, and it takes an SRV.
//!
//! Paths are the machine code's: what a wave runs for other lanes first (the
//! other side of a branch) is before the code after it.
// shortcut: a load takes the SRV also where the program stores to the same
// memory later. That store's UAV aliases it, and a host may move the load
// past the store. Keeping the UAV for such loads needs their addresses: by
// buffer, a program that updates one in place would keep all its slow loads.
// shortcut: plain LDS accesses and loads order nothing, so a lane that waits
// for a value in a loop of them alone is not seen as told of a write.

use crate::gfx10::Fields;
use crate::ir::{Block, Inst};

/// The glc bit of a buffer, image or global access.
fn glc(inst: &Inst) -> bool {
    match &inst.fields {
        Fields::Buffer { cache, .. }
        | Fields::Image { cache, .. }
        | Fields::Flat { cache, .. } => cache.glc,
        _ => false,
    }
}

/// A load that bypasses the caches.
pub(super) fn coherent_load(inst: &Inst) -> bool {
    glc(inst) && inst.name().contains("_load")
}

/// An atomic that returns the old value.
pub(super) fn returning_atomic(inst: &Inst) -> bool {
    glc(inst) && inst.name().contains("atomic")
}

/// Whether loads after `inst` may be after a write.
fn orders(inst: &Inst) -> bool {
    let name = inst.name();
    match inst.fields {
        Fields::Ds { gds, .. } => {
            let plain = ["ds_read", "ds_write", "ds_swizzle"];
            gds || !(plain.iter().any(|p| name.starts_with(p)) || name.contains("permute"))
        }
        _ => {
            name.contains("store")
                || name.contains("atomic")
                || name == "s_barrier"
                || name.ends_with("_inv")
                || coherent_load(inst)
        }
    }
}

/// For each block, the first of its instructions that may come after a write
/// ([`orders`]); past the end where none does.
pub(super) fn after_writes(blocks: &[Block]) -> Vec<usize> {
    let mut first: Vec<usize> = blocks
        .iter()
        .map(|b| b.insts.iter().position(orders).map_or(usize::MAX, |i| i + 1))
        .collect();
    let mut todo: Vec<usize> = (0..blocks.len())
        .filter(|&b| first[b] != usize::MAX)
        .flat_map(|b| blocks[b].exit.successors())
        .collect();
    while let Some(b) = todo.pop() {
        if std::mem::replace(&mut first[b], 0) != 0 {
            todo.extend(blocks[b].exit.successors());
        }
    }
    first
}
