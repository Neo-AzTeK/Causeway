//! The graphics heap: functions where the title says that a range of it is
//! written.

use super::Site;

/// Which function a [`Site`] of [`SERIES_1_0_2_1`] is, by index.
pub const FLUSH_RANGE: usize = 0;

/// Series 1.0.2.1.
pub const SERIES_1_0_2_1: &[Site] = &[
    // `flush_range(address, len)`: the title wrote `[address, address + len)`
    // and writes it back from the CPU's cache; its first instruction is
    // `lea rax, [rdx + rcx - 1]`.
    Site {
        name: "heap flush range",
        rva: 0x4E4_B670,
        prologue: &[0x48, 0x8D, 0x44, 0x0A, 0xFF],
        rip_relative: &[],
    },
];
