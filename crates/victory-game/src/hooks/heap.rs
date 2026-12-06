//! The graphics heap: the functions where the title says that a range of it
//! is written, and the layouts of the structures they are passed. Everything
//! here is for one build (`SERIES_1_0_2_1`); `apps/victory`'s
//! `title_hooks.rs` turns each call into `victory_gpu::announce` calls; what
//! each function means is [`super::heap_events`].
//!
//! Each function is reached by direct calls, a pointer or a jump to its
//! entry and has no inlined copy, so a detour at the entry sees every call.
//! The names are ours.

use super::Site;

/// Which function a [`Site`] of [`SERIES_1_0_2_1`] is, by index.
///
/// The cache write-back of a range, `(address, len)`: the range is final.
pub const FLUSH_RANGE: usize = 0;
/// Moves each frame heap to its next buffer (new base, cursors reset); runs
/// on the update thread with the render thread idle.
pub const FRAME_FLIP: usize = 1;
/// The graphics queue's enqueue of a batch of lists.
pub const QUEUE_LISTS: usize = 2;
/// The compute queues' enqueue of a batch.
pub const QUEUE_BATCH: usize = 3;
/// A batch that is never executed: its pages go back to the free list.
pub const QUEUE_DISCARD: usize = 4;
/// A graphics context's mid-frame enqueue that keeps its page.
pub const CONTEXT_KICK: usize = 5;
/// An async compute context's enqueue that keeps its page.
pub const COMPUTE_KICK: usize = 6;
/// The end of a render phase, which enqueues when the context's flag says.
pub const PHASE_SUBMIT: usize = 7;
/// Writers of a material's constants (blocks and texture-slot table):
/// create, set one parameter, copy one parameter, set a slot, rebuild the
/// table.
pub const CONSTANTS_CREATE: usize = 8;
pub const CONSTANTS_SET: usize = 9;
pub const CONSTANTS_COPY: usize = 10;
pub const SLOT_SET: usize = 11;
pub const SLOT_REBUILD: usize = 12;
/// Binds a material's constants for a draw and stamps their handles.
pub const CONSTANTS_BIND: usize = 13;
/// Writes one 48-byte record of the record pool.
pub const RECORD_REBUILD: usize = 14;
/// Writes the 92-byte draw record of an item.
pub const DRAW_RECORD_BUILD: usize = 15;
/// The first call of a view's finish job: fills the per-LOD instance lists
/// of its items.
pub const VIEW_LISTS_FINISH: usize = 16;
/// How many sites there are.
pub const COUNT: usize = 17;

/// The XMem flags of the reservations that make up the graphics heap.
pub const GRAPHICS_HEAP_FLAGS: u64 = 0x27;

const fn site(name: &'static str, rva: usize, prologue: &'static [u8]) -> Site {
    Site {
        name,
        rva,
        prologue,
        rip_relative: &[],
    }
}

/// Series 1.0.2.1, in the order of the indices above.
pub const SERIES_1_0_2_1: &[Site] = &[
    // First instruction `lea rax, [rdx + rcx - 1]`.
    site(
        "heap flush range",
        0x4E4_B670,
        &[0x48, 0x8D, 0x44, 0x0A, 0xFF],
    ),
    // Starts with a RIP-relative load of the buffer index (`movzx eax,
    // byte [rip + disp]`), whose displacement the copy adjusts.
    Site {
        name: "frame flip",
        rva: 0x267_84B0,
        prologue: &[0x0F, 0xB6, 0x05, 0x4D, 0x5E, 0x13, 0x05],
        rip_relative: &[3],
    },
    site(
        "queue lists",
        0x2A_42D0,
        &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55],
    ),
    site(
        "queue batch",
        0x60_7530,
        &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55],
    ),
    site(
        "queue discard",
        0x1F_6130,
        &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55],
    ),
    site("context kick", 0x5_7300, &[0x41, 0x57, 0x41, 0x56, 0x56]),
    site("compute kick", 0x9_4460, &[0x41, 0x57, 0x41, 0x56, 0x56]),
    site(
        "phase submit",
        0x6_0780,
        &[0x56, 0x53, 0x48, 0x83, 0xEC, 0x28],
    ),
    site(
        "constants create",
        0x4F9_66A0,
        &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55],
    ),
    site(
        "constants set",
        0x4F9_6890,
        &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55],
    ),
    site(
        "constants copy",
        0x128_08C0,
        &[0x41, 0x57, 0x41, 0x56, 0x41, 0x54],
    ),
    site(
        "slot set",
        0x4F6_69B0,
        &[0x41, 0x57, 0x41, 0x56, 0x41, 0x54],
    ),
    site("slot rebuild", 0x249_A790, &[0x55, 0x41, 0x57, 0x41, 0x56]),
    site(
        "constants bind",
        0x4DA_8BD0,
        &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55],
    ),
    site(
        "record rebuild",
        0x4F3_F640,
        &[0x41, 0x56, 0x56, 0x57, 0x53],
    ),
    site(
        "draw record build",
        0x35A_3B80,
        &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55],
    ),
    site(
        "view lists finish",
        0x3_1890,
        &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55],
    ),
];

/// The structures the functions above are passed, and the title's globals
/// (offsets in the image), as one build lays them out.
#[derive(Debug, Clone, Copy)]
pub struct Layout {
    pub frame_heaps: FrameHeaps,
    pub transient: Transient,
    pub materials: Materials,
    pub records: Records,
    pub views: Views,
    /// In a draw item: the address of its draw record; and the record's size.
    pub draw_record_at: usize,
    pub draw_record: usize,
}

/// The frame heaps as globals hold them, valid once the title has laid
/// them out. Heaps are numbered 0 to 5.
#[derive(Debug, Clone, Copy)]
pub struct FrameHeaps {
    /// Per heap the current buffer's base, eight bytes each (plain stores).
    pub base: usize,
    /// Per heap eight bytes: the low dword is the bottom cursor, the high
    /// dword the top cursor, byte offsets from the base.
    pub state: usize,
    /// Per heap `buffer_slots` buffer addresses of eight bytes, `buffer_stride`
    /// apart; slots past the heap's count are 0.
    pub buffers: usize,
    pub buffer_stride: usize,
    pub buffer_slots: usize,
    /// Per heap its size in bytes and its count of buffers (u32 each).
    pub sizes: usize,
    pub counts: usize,
    /// The heaps the CPU writes bottom up and a write-back job writes back.
    pub written_back: [usize; 3],
    /// The heap only the card writes.
    pub card_only: usize,
    /// The heap the CPU writes the instance lists in (no write-back
    /// announces them).
    pub lists: usize,
    /// The pool region the write-back job writes back whole: its address and
    /// its size in bytes (u64 each).
    pub pool: usize,
    pub pool_size: usize,
}

/// The transient pool and what the enqueues read of its pages.
#[derive(Debug, Clone, Copy)]
pub struct Transient {
    /// Written once when the pool is made: page 0's address (u64), the size
    /// in bytes (u64), the page count and the page size (u32 each).
    pub pool_base: usize,
    pub pool_size: usize,
    pub page_count: usize,
    pub page_size: usize,
    /// In a batch: its first entry. In an entry: the next entry and the head
    /// of its freed page chain. In a page record: the next record and the
    /// page's memory. Chains end at 0.
    pub batch_entries_at: usize,
    pub entry_next_at: usize,
    pub entry_freed_at: usize,
    pub page_next_at: usize,
    pub page_memory_at: usize,
    /// In an entry: the head of the chain of pages first taken while it was
    /// its context's newest entry; in a page record: the next on that chain.
    pub entry_taken_at: usize,
    pub page_next_taken_at: usize,
    /// In a context's page state: the current page record (0: none), the
    /// top-down cursor and the bytes left (u32).
    pub page_at: usize,
    pub cursor_at: usize,
    pub left_at: usize,
    /// The granule of the trim before a keeping enqueue: the cursor goes
    /// down by `min(cursor % trim, bytes left)`.
    pub trim: usize,
    /// In a graphics context: its page state, and the byte the phase end
    /// acts on when it equals `submit_flag`.
    pub context_page_state_at: usize,
    pub submit_flag_at: usize,
    pub submit_flag: u8,
}

/// A material's constants in the constants pool. `P = *material` and
/// `S = *P`. The material holds handles (16 bytes each: pointer, stamp) at
/// `handles_at`: block `i` at handle `i`, the slot table at handle `n` when
/// it has slots.
#[derive(Debug, Clone, Copy)]
pub struct Materials {
    pub handles_at: usize,
    pub handle: usize,
    pub stamp_at: usize,
    /// In S: `n`, the count of blocks (a byte); the pointer to their sizes
    /// (u16 each); the pointer to the parameter table, whose entry for
    /// parameter `p` (from 1) is at `param_stride * (p - 1)`.
    pub block_count_at: usize,
    pub block_sizes_at: usize,
    pub params_at: usize,
    pub param_stride: usize,
    /// In a parameter's entry: the index of its block (u16) and its kind
    /// (a byte; `param_constant` means its bytes lie in a block).
    pub param_block_at: usize,
    pub param_kind_at: usize,
    pub param_constant: u8,
    /// In P: the slot table's slot count (a byte; `table_slot` bytes each).
    pub table_slots_at: usize,
    pub table_slot: usize,
    /// In the bind descriptor (bytes): the table's root constant
    /// (`no_root_constant`: none) and its view flag; then the count of
    /// texture indices, the indices, the count of blocks and their indices.
    pub bind_root_at: usize,
    pub bind_view_at: usize,
    pub bind_textures_at: usize,
    pub no_root_constant: u8,
}

/// The record pool, as the 48-byte record writer fills it.
#[derive(Debug, Clone, Copy)]
pub struct Records {
    /// In the set: the word that is negative when a record is to be written.
    pub rebuild_at: usize,
    /// The bits of the return value that are the record's index.
    pub index_mask: u64,
    /// The image offset of the pool descriptor (a pointer); in it the records'
    /// base (a pointer) and their stride (u32); the record's size.
    pub pool: usize,
    pub records_at: usize,
    pub stride_at: usize,
    pub record: usize,
}

/// What a view's finish job reads and fills.
#[derive(Debug, Clone, Copy)]
pub struct Views {
    /// In the view: its id (i32).
    pub view_at: usize,
    /// Per view, `list_stride` bytes apart from `lists` (an image offset): a
    /// u32 count at `count_at` and the entries' address at `entries_at`.
    pub lists: usize,
    pub list_stride: usize,
    pub count_at: usize,
    pub entries_at: usize,
    /// An entry's size and where it holds its entity.
    pub entry: usize,
    pub entry_entity_at: usize,
    /// An entity is passed over when its byte at `skip_at` has `skip_bit`.
    pub skip_at: usize,
    pub skip_bit: u8,
    /// An entity's items: a u32 count at `item_count_at`, their addresses
    /// from `items_at`, at most `items_most`; an address of 0 is no item.
    pub item_count_at: usize,
    pub items_at: usize,
    pub items_most: usize,
    /// The u32 of an item naming its view (bits from `view_shift`) and its
    /// sub-item (`sub_mask` at `sub_shift`); the job fills sub-item 0.
    pub item_key_at: usize,
    pub view_shift: u32,
    pub sub_shift: u32,
    pub sub_mask: u32,
    /// An item's per-LOD lists: `lods` addresses from `lod_lists_at` (0: no
    /// list), each `list_entry` bytes per entry, as many entries as the u32
    /// at `record_count_at` of the item's draw record says.
    pub lod_lists_at: usize,
    pub lods: usize,
    pub list_entry: usize,
    pub record_count_at: usize,
}

/// Series 1.0.2.1.
pub const LAYOUT_SERIES_1_0_2_1: Layout = Layout {
    frame_heaps: FrameHeaps {
        base: 0x77A_E310,
        state: 0x77A_E340,
        buffers: 0x77A_E1D0,
        buffer_stride: 0x18,
        buffer_slots: 3,
        sizes: 0x77A_E260,
        counts: 0x77A_E280,
        written_back: [1, 2, 3],
        card_only: 4,
        lists: 5,
        pool: 0x77A_E390,
        pool_size: 0x77A_E398,
    },
    transient: Transient {
        pool_base: 0x75D_F1B8,
        pool_size: 0x75D_F1D0,
        page_count: 0x75D_F1C8,
        page_size: 0x75D_F1CC,
        batch_entries_at: 0x58,
        entry_next_at: 0x70,
        entry_freed_at: 0x68,
        page_next_at: 0x38,
        page_memory_at: 0x10,
        entry_taken_at: 0x60,
        page_next_taken_at: 0x30,
        page_at: 0x88,
        cursor_at: 0x90,
        left_at: 0x98,
        trim: 0x80,
        context_page_state_at: 0x1_2780,
        submit_flag_at: 0xC,
        submit_flag: 1,
    },
    materials: Materials {
        handles_at: 0x30,
        handle: 16,
        stamp_at: 8,
        block_count_at: 0,
        block_sizes_at: 24,
        params_at: 80,
        param_stride: 16,
        param_block_at: 8,
        param_kind_at: 12,
        param_constant: 3,
        table_slots_at: 3325,
        table_slot: 4,
        bind_root_at: 0,
        bind_view_at: 1,
        bind_textures_at: 2,
        no_root_constant: 0xFF,
    },
    records: Records {
        rebuild_at: 16,
        index_mask: 0x3F_FFFF,
        pool: 0x8F2_37C8,
        records_at: 16,
        stride_at: 32,
        record: 48,
    },
    views: Views {
        view_at: 0x184,
        lists: 0x856_3F08,
        list_stride: 16,
        count_at: 4,
        entries_at: 8,
        entry: 24,
        entry_entity_at: 8,
        skip_at: 0x33C,
        skip_bit: 4,
        item_count_at: 0x2B0,
        items_at: 0x160,
        items_most: 23,
        item_key_at: 0xA0,
        view_shift: 25,
        sub_shift: 23,
        sub_mask: 3,
        lod_lists_at: 0x28,
        lods: 4,
        list_entry: 4,
        record_count_at: 32,
    },
    draw_record_at: 0x60,
    draw_record: 92,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sites_are_distinct_and_well_formed() {
        assert_eq!(SERIES_1_0_2_1.len(), COUNT);
        for (i, s) in SERIES_1_0_2_1.iter().enumerate() {
            assert!(s.prologue.len() >= 5, "{}: room for a jump", s.name);
            assert!(
                s.rip_relative.iter().all(|&at| at + 4 <= s.prologue.len()),
                "{}",
                s.name
            );
            assert!(
                SERIES_1_0_2_1[i + 1..]
                    .iter()
                    .all(|o| o.rva != s.rva && o.name != s.name),
                "{} is listed twice",
                s.name
            );
        }
    }

    #[test]
    fn the_indices_name_their_sites() {
        let name = |i: usize| SERIES_1_0_2_1[i].name;
        assert_eq!(name(FLUSH_RANGE), "heap flush range");
        assert_eq!(name(FRAME_FLIP), "frame flip");
        assert_eq!(name(VIEW_LISTS_FINISH), "view lists finish");
        assert_eq!(name(RECORD_REBUILD), "record rebuild");
    }
}
