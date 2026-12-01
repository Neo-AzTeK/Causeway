//! Title memory as the card driver's own (`VICTORY_UM=1`; Linux, AMD, the
//! RADV that `tools/radv-um/setup.sh` builds).
//!
//! The console shares one memory between CPU and GPU, and a title's GPU
//! addresses are its CPU addresses. Elsewhere we copy what the GPU uses
//! (`crate::shadow`) or open title memory in place (`crate::inplace`). Here
//! the patched driver goes further: it allocates the memory itself (system
//! or video memory), shows it to the title at the title's own addresses, and
//! gives the card the same addresses, so CPU and GPU share every byte with no
//! copy either way. The driver is reached through Vulkan from inside the
//! process (`driver`); D3D12 reaches the same memory by opening the title's
//! address range as heaps.
//!
//! Whether the device can is decided by `caps::unified_memory` from
//! `Caps::unified_memory`, which `driver::caps` fills by using the driver
//! once. Design and steps: `docs/TODO/radv-unified-memory.md`.

#[cfg(windows)]
pub(crate) mod driver;
#[cfg(windows)]
pub mod title;

/// Whether the card driver's pool shows title memory at `at` (never off
/// Windows).
pub(crate) fn holds(at: usize) -> bool {
    #[cfg(windows)]
    return title::holds(at);
    #[cfg(not(windows))]
    {
        let _ = at;
        false
    }
}

/// The unit of the title's unified address range: a reservation's size and
/// alignment there. Large enough that a page table of the range stays small.
pub const CELL: usize = 4 << 20;

/// The title addresses the driver takes as card addresses, first and end.
/// shortcut: 128 GiB, below the console's 2^40 limit for title memory: the
/// patched driver must keep the whole range free of its own allocations, and
/// 2^37 is what it was made with. A title asking for more is refused there.
pub const SPACE: (usize, usize) = (CELL, 1 << 37);

/// Video memory title pools may take, from the size of the heap the CPU
/// maps (resizable BAR): a quarter, and at least 1 GiB. The rest stays for
/// our host copies, textures and the driver.
/// shortcut: a fixed share. The live budget (`crate::vram`) is the better
/// bound once pools move (`docs/TODO/radv-unified-memory.md`, step 4).
pub(crate) fn card_room(heap: u64) -> u64 {
    const GIB: u64 = 1 << 30;
    (heap / 4).max(GIB).min(heap)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    #[test]
    fn card_room_is_a_quarter_with_a_floor() {
        assert_eq!(card_room(16 * GIB), 4 * GIB);
        assert_eq!(card_room(8 * GIB), 2 * GIB);
        assert_eq!(card_room(2 * GIB), GIB);
        // Never more than the heap itself.
        assert_eq!(card_room(GIB / 2), GIB / 2);
    }

    #[test]
    fn space_is_whole_cells_below_the_title_limit() {
        assert_eq!(SPACE.0 % CELL, 0);
        assert_eq!(SPACE.1 % CELL, 0);
        assert!(SPACE.0 < SPACE.1);
        assert!(SPACE.1 <= 1 << crate::caps::TITLE_ADDRESS_BITS);
    }
}
