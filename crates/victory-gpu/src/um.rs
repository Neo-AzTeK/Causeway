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
pub(crate) mod residency;
#[cfg(windows)]
pub mod title;

/// The card driver's mirrors of the title range: one card mapping of the
/// whole of `SPACE`, which D3D12 opens chunk by chunk. A chunk starts every
/// `STRIDE` bytes from `SPACE.0` and is `CHUNK` long (or to the range's
/// end), so chunks overlap and any range of up to `CHUNK - STRIDE` bytes
/// lies whole in the chunk its start falls in. The patched driver takes a
/// heap opened at exactly those bounds as the mirror.
pub(crate) mod mirror {
    use super::SPACE;

    pub(crate) const STRIDE: u64 = 2 << 30;
    pub(crate) const CHUNK: u64 = 0xf000_0000;
    const PAGE: u64 = 64 << 10;

    /// The chunk holding `[at, at + n)` whole: its number, start and length.
    pub(crate) fn chunk_of(at: u64, n: u64) -> Option<(usize, u64, u64)> {
        let (first, end) = (SPACE.0 as u64, SPACE.1 as u64);
        let (start, stop) = placed(at, n);
        let stop = start.checked_add(stop)?;
        if start < first || stop > end {
            return None;
        }
        let k = (start - first) / STRIDE;
        let chunk = first + k * STRIDE;
        let len = CHUNK.min(end - chunk);
        (stop <= chunk + len).then_some((k as usize, chunk, len))
    }

    /// The buffer over `[at, at + n)`: from the 64 KiB page holding `at`
    /// (placements are page aligned) to the page end after it; start and
    /// length.
    pub(crate) fn placed(at: u64, n: u64) -> (u64, u64) {
        let start = at & !(PAGE - 1);
        (start, (at + n.max(1)).next_multiple_of(PAGE) - start)
    }
}

/// Whether the card driver's pools show all of `[at, at + n)` (never off
/// Windows).
pub(crate) fn covers(at: usize, n: usize) -> bool {
    #[cfg(windows)]
    return title::covers(at, n);
    #[cfg(not(windows))]
    {
        let _ = (at, n);
        false
    }
}

/// Where the pools' shown ranges that follow one another from `at` end
/// (`at` itself where none shows it; diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn shown_to(at: usize) -> usize {
    #[cfg(windows)]
    return title::shown_to(at);
    #[cfg(not(windows))]
    at
}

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
    fn a_range_lies_whole_in_one_mirror_chunk() {
        use mirror::*;
        let first = SPACE.0 as u64;
        assert_eq!(chunk_of(first, 1), Some((0, first, CHUNK)));
        // Past the first stride: the second chunk, which overlaps the first.
        assert_eq!(chunk_of(first + STRIDE + 5, 10).map(|c| c.0), Some(1));
        // A range crossing a stride boundary stays in the earlier chunk.
        assert_eq!(chunk_of(first + STRIDE - 4096, 8192).map(|c| c.0), Some(0));
        // The last chunk ends with the range; outside it, none.
        let last = chunk_of(SPACE.1 as u64 - 4096, 4096).expect("last");
        assert_eq!(last.1 + last.2, SPACE.1 as u64);
        assert_eq!(chunk_of(SPACE.1 as u64, 1), None);
        assert_eq!(chunk_of(0, 1), None);
        // Too long for any chunk.
        assert_eq!(chunk_of(first + STRIDE - 4096, CHUNK), None);
        assert_eq!(placed(0x1_0001_2345, 16), (0x1_0001_0000, 64 << 10));
    }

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
