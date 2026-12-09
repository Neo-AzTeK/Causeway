//! DXIL emission: a console vertex, pixel, compute
//! or mesh shader as a PC DXIL container (SM 6.6) that host D3D12 accepts.
//! Compute shaders keep the console's thread-group size; one that depends
//! on the lane layout (cross-lane operations) declares a wave size
//! (`WaveSize`), so the host device must support it: 32 where waves of 32
//! behave as the console's would (a console wave of 64 may be made as two,
//! see [`Options::wave64_native`]), otherwise the console's.
//!
//! What the host binds for a translated shader ([`HostShader`]):
//!
//! * **User data** at `b0, space 0` (32-bit root constants or a constant
//!   buffer, per stage): dword `index` holds a root parameter's value, as
//!   [`UserData`] lists. A root-constant dword is the constant. A
//!   descriptor table is the byte offset of its first descriptor in its
//!   heap: the descriptor index times 32 for CBV/SRV/UAV tables, times 16
//!   for sampler tables (the console's descriptor sizes; the code adds
//!   offsets in those units). The heap bases of dynamic resources are 0
//!   and not listed.
//! * **Descriptors** through SM 6.6 `ResourceDescriptorHeap[]` and
//!   `SamplerDescriptorHeap[]`, at the index the console address gives, so
//!   the host heaps keep the title's descriptor order. The root signature
//!   needs `CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED` and
//!   `SAMPLER_HEAP_DIRECTLY_INDEXED`.
//! * **Immediate samplers** as static samplers `s<n>, space 0`, `n` the
//!   position in [`HostShader::samplers`] (the console sampler words) and
//!   [`HostShader::static_samplers`] (the same decoded into a D3D12 static
//!   sampler description). Comparison sampling: an
//!   immediate sampler it uses has a comparison filter there (bit 0x80);
//!   a heap sampler it uses must be a comparison sampler on the host. One
//!   of two immediate samplers chosen by uniform control flow takes two
//!   entries; the sampling runs with both and the result is chosen.
//! * **Root CBVs** as root descriptors `b<i>` in [`ROOT_CBV_SPACE`], `i`
//!   the title's root parameter index ([`HostShader::root_cbvs`]); the
//!   address the title sets is the buffer's.
//! * **Root SRVs and root UAVs** (raw buffers) are
//!   resource-heap views the host makes: a raw SRV (UAV) of the whole host
//!   copy holding the root address, at the heap index the host writes into
//!   the [`HostShader::user_data`] entry marked [`ROOT_SRV_VIEW`]
//!   ([`ROOT_UAV_VIEW`]) (dword `index` = the root descriptor's own first
//!   user-data dword, which such a program never reads as data), and the
//!   root address's byte offset in that copy into the entry marked
//!   [`ROOT_VIEW_OFFSET`] (its second); the shader adds that offset to
//!   every offset it reads at. A view rather than a host root descriptor
//!   because root descriptors have no bounds (reading past the copy would
//!   reach other memory or fault); through the view such a read gives 0
//!   and writes there are dropped. One view per
//!   host copy (and kind) serves every draw of a list. In programs that
//!   use title memory (below) root SRVs and UAVs are title memory instead;
//!   elsewhere [`HostShader::root_srvs`] and [`HostShader::root_uavs`]
//!   hold only the host's own tables (`VIEW_STRIDES`).
//! * **Vertex fetch**. The title's mesh and
//!   vertex programs fetch vertices themselves with typed-format loads
//!   (`tbuffer_load_format_*`): the format (8_8_8_8 unorm, 16_16 snorm,
//!   2_10_10_10 unorm, 8_8_8_8 and 16_16_16_16 uint...) is in the
//!   instruction, so the translation reads raw bytes and converts them
//!   itself. Their descriptors are built around a root SRV (stride 1, no
//!   record limit): the shader reads it as the root SRV view above. The
//!   vertex index, the stride and the attribute offset are the shader's
//!   own arithmetic on data in that buffer (per-stream headers), not
//!   descriptor fields.
//! * **Buffer views in the heap** are declared by how the shader reads
//!   them: raw (ByteAddressBuffer) for dword loads and stores, atomics and
//!   typed-format loads without an index; structured with the used-resource
//!   entry's stride when indexed; typed with four 32-bit float channels for
//!   `buffer_load_format_*` and `buffer_store_format_*`. The host's view at
//!   that index must be of that kind and start at the console descriptor's
//!   base address (raw: `R32_TYPELESS` with the raw flag), whatever kind the
//!   title's view description says. Typed-format loads from heap
//!   descriptors (many world compute programs, ray-tracing material
//!   resolves) read raw views this way. Buffers read by element through
//!   the resource heap (no used-resource entry, so no stride) are raw too,
//!   addressed at element × the view's stride + offset, the stride from
//!   the view-stride table: root SRV `t`[`VIEW_STRIDES`] in
//!   [`ROOT_CBV_SPACE`], listed in [`HostShader::root_srvs`], whose dword
//!   [`VIEW_TABLE_HEADER`] + `i` the host keeps at the byte stride of the
//!   buffer view at heap index `i`.
//! * **Constant buffers in the heap**: scalar buffer
//!   loads through a descriptor taken from the resource heap itself (root
//!   type 5, so no used-resource entry) read a raw buffer view, not a
//!   constant buffer view: the title's constant buffers are 16-byte
//!   aligned, the host's views 256. The host makes a raw view at the
//!   constant buffer's address for each constant buffer view in the heap.
//!   Constant buffers in descriptor tables are read the same way (scalar
//!   loads and per-lane rows), so tables are never copied per draw.
//! * **Rectangle lists** ([`rectangle_gs`]): a geometry shader made from a
//!   vertex shader's outputs completes each rectangle with its fourth
//!   corner opposite the right angle ([`right_angle`]), as the console's
//!   hardware does.
//! * **Heap indices** are clamped to the host's last
//!   view heap index (samplers: [`HEAP_SAMPLERS`] − 1), so an index past the
//!   heap (data still wrong; the console would read whatever memory follows
//!   its heap) reads nothing instead of faulting the device. Hosts cap
//!   their view heaps differently (e.g. 1,000,000 slots on NVIDIA), so the
//!   limit is not a constant: it is dword 0 of the view-stride table (the
//!   header, [`VIEW_TABLE_HEADER`] dwords), which every shader taking a
//!   view heap index lists in [`HostShader::root_srvs`].
//! * **Title slots past the host heap**: a host may
//!   hold fewer view slots than the title's heap (e.g. NVIDIA: 1,000,000, the
//!   title 1,245,184). Indices a shader takes from the resource heap itself
//!   (title slots) from header dword 2 on read their remap entry, which
//!   follows the strides (header dword 3 entries, the index past them
//!   clamped to the last): the host slot the host made that title slot in,
//!   or its null SRV. Table indices are the host's own and are not
//!   remapped. Where the host holds the whole heap, dword 2 is the heap's
//!   end and the one entry the null SRV: as the clamp.
//! * **Buffer views at computed heap indices**: a
//!   buffer read through a descriptor the shader takes from the resource
//!   heap itself first looks up the view-stride table (root SRV
//!   `t`[`VIEW_STRIDES`], which covers every index of the heap, dynamic
//!   slots too); where it holds 0 (no buffer view there) the shader reads
//!   the heap index in header dword 1 instead (for unordered access the
//!   index below), which the host keeps a null raw buffer SRV (UAV). The
//!   index comes from data, and a texture descriptor read as a buffer one
//!   is a wild address (the texture's shifted 8 bits down: GPU faults at
//!   low addresses).
//! * **Heap access** ([`HostShader::heap`], [`HostShader::heap_writes`]):
//!   whether the shader takes descriptors from the
//!   resource heap itself, and unordered access views among them; the
//!   host then keeps everything the heap's views reach current, and
//!   copies back what such views may have written.
//!
//! * **Texture atomics**: a texture UAV the shader uses
//!   atomically is declared a 32-bit unsigned single-channel view; the
//!   host's view at that index must be an R32 integer view. Global loads
//!   from a root SRV read it raw. 64-bit texture atomics (two dwords per
//!   value) are SM 6.6's on typed heap resources: the
//!   host's view must be `R32G32_UINT` (low dword in R) and the device must
//!   report 64-bit atomics on typed resources (options 9) and on descriptor
//!   heap resources (options 11), else the pipeline is refused.
//!
//! * **Root parameters past the user SGPRs**: a
//!   compute program whose root signature does not fit its 16 user SGPRs
//!   loads the rest from memory whose 40-bit address is in user data 0-1;
//!   the table starts with user-data dword 16. They are user data as any
//!   other: the host fills dword `index` as above.
//! * What shaders write through a root UAV is the title's to see.
//! * **Title memory**: accesses at addresses the program computes (pointers in root
//!   constants or loaded from memory, BVH nodes) go through a page table,
//!   the root SRV `t0` in [`MEMORY_SPACE`] ([`HostShader::memory`]), dwords:
//!   4096 level-1 entries for address bits 28-39 (a level-2 block number,
//!   0 for none), then blocks of 4096 entries for bits 16-27 (64 KiB pages),
//!   two dwords each: the resource-heap index of the first of the
//!   [`MEMORY_VIEWS`] views of the host memory holding the page (a raw SRV,
//!   then a raw UAV of it, for writes and for loads of memory the program
//!   also writes that may come after a write, which an SRV's loads need not
//!   see: `ordering`), with
//!   [`MEMORY_DROPS_WRITES`] set where writes to the page are dropped (the
//!   shader gives them the null views' UAV; loads are not changed), and the
//!   low dword of the title address that memory starts at (byte offset =
//!   address low dword - it). Block 0 names null views, without that bit
//!   (its entry 0 is how the shader tells a miss, and where it finds the
//!   null UAV); addresses at or above 2^40 use it. The
//!   root UAV `u0` in [`MEMORY_SPACE`] ([`HostShader::memory_writes`]) takes
//!   bit `block × 4096 + page` for each page a shader writes (pages of an
//!   access's first and last byte: what the host copies back) and for each
//!   page with no copy an access reached, or for an address whose 256 MiB
//!   region has no block, bit `level-1 index` (block 0's bits). Reads there
//!   give 0, writes are dropped. In such a program (and one with root
//!   parameters past its user SGPRs) root SRVs and UAVs are title memory
//!   too: no root views; the shader reads their addresses as user data
//!   (root type [`RootType::Descriptor`] in [`HostShader::user_data`],
//!   dword 0 the address's low dword, 1 the high), and the host must have
//!   a copy holding each such address.
//! * **View addresses** ([`HostShader::view_addresses`]): a buffer
//!   descriptor's dwords 0-1 read as numbers (the BVH SRV's base address)
//!   come from the root SRV `t1` in [`MEMORY_SPACE`]: per resource-heap
//!   index, two dwords, the buffer view's title address (high dword bits
//!   0-15; stride bits 0), zeros for no buffer view.
//! * **Write marks** ([`HostShader::view_marks`], with
//!   [`Options::view_marks`]): every store or atomic
//!   through an unordered buffer view from the heap (tables, the heap
//!   itself, root UAVs as their heap views) also sets bits in the root UAV
//!   `u`[`VIEW_WRITES`] in [`MEMORY_SPACE`], a bitmap of
//!   [`VIEW_WRITE_BITS`] bits, so the host copies back only what shaders
//!   wrote. The root SRV `t`[`VIEW_MARKS`] there holds two dwords per heap
//!   index: a base bit and a phase (0-65535); a write of byte `x` of the
//!   view (its offset in the view, an element times the stride plus the
//!   offset) sets bit `base + ((phase + x) >> 16)`, for the access's first
//!   and last byte, at most [`VIEW_WRITE_BITS`] − 1. Base
//!   [`VIEW_MARK_NONE`]: nothing is marked. The host gives each copy of
//!   title memory a run of bits, one per 64 KiB title page it touches, and
//!   a view the bit of its first byte's page as base with that byte's
//!   offset in its page as phase. Writes at computed addresses mark the
//!   page-table bitmap instead ("Title memory").
//! * **Read marks** ([`HostShader::view_marks`], with
//!   [`Options::view_reads`]): a descriptor taken from the resource heap at
//!   a computed index (not a table, not a sampler) sets bit
//!   [`VIEW_WRITE_BITS`] + its host slot of the same bitmap, at most
//!   [`VIEW_READ_BITS`] − 1 past it, so the host knows which slots
//!   shaders picked: it keeps and makes only those textures. A load first,
//!   the atomic only where the bit is clear. The bitmap then holds
//!   [`VIEW_WRITE_BITS`] + [`VIEW_READ_BITS`] bits.
//! * **Signatures** as the console container has them (same semantics,
//!   registers and masks), so the input layout and stage linking are the
//!   title's; pixel outputs are plain 32-bit values.
//! * **Mesh shaders** ([`HwStage::Ms`], `ms_6_6`): user data and
//!   descriptors as above (the root constants visible to the mesh stage);
//!   the pipeline is a mesh pipeline (pipeline-state stream, no input
//!   layout) with the title's pixel shader. The thread group is the
//!   console's in lanes (`[numthreads]` in the DXIL), the vertex and
//!   primitive maxima its own, triangles only, no wave size required. The
//!   console numbers groups in x only: the draw path passes the title's
//!   count as `DispatchMesh(x, 1, 1)`. Per-primitive outputs (`PSG1`) are
//!   the console's, without `SV_PrimitiveID` and `SV_CullPrimitive` (the
//!   console never exports them).
//! * **Mesh shaders as compute** ([`Options::mesh_as_compute`]), for
//!   hosts without mesh shaders, and always for a mesh program past
//!   what a host's mesh stage takes ([`MeshIo::beyond_host`], the outputs'
//!   bytes [`MESH_OUTPUT_BYTES`]): the
//!   mesh program is made
//!   as a compute shader of the same group, which writes its vertices and
//!   triangles to two raw root UAVs in [`MESH_SPACE`] instead of
//!   outputting them. Group `g` (counted from the dispatch's first),
//!   vertex `v`: element `e` of the output signature, channel `c`, at byte
//!   `(g * max_vertices + v) * stride + e * 16 + 4 * c` of `u0`, where
//!   `stride` is 16 bytes per element ([`MeshVertexShader::stride`]);
//!   primitive `p`: three dwords at `(g * max_primitives + p) * 12` of `u1`,
//!   the vertex indices `g * max_vertices + i` (from the dispatch's first
//!   vertex; a culled primitive's three the group's vertex 0: no area). The
//!   host then draws the triangles as an indexed list (`R32_UINT`) with the
//!   vertex shader [`mesh_vertex_shader`] makes, which reads vertex
//!   `SV_VertexID` from the raw root SRV `t0` in [`MESH_SPACE`] and outputs
//!   the mesh program's signature, so its pixel shader links unchanged.
//!   A dispatch may run part of the title's groups (the host splits
//!   dispatches larger than its scratch): the group number the program
//!   sees is its group id plus dword 0 of the raw root SRV `t1` in
//!   [`MESH_SPACE`]; the scratch addresses count from the dispatch's
//!   first group, plus dwords 1 (vertices) and 2 (triangles) of `t1`, byte
//!   offsets into `u0` and `u1`: a host may bind both views once to the
//!   scratch's start and give each dispatch its place there through `t1`
//!   alone, which an indirect record need not set. Per-primitive outputs are refused (the title's programs
//!   have none). The compute shader asks for no wave size and needs none:
//!   mesh code reads no other lane (cross-lane operations are refused but
//!   quad-local ones, and a 1D group's quads are threads 4n..4n+3 at any
//!   wave size), and the console lane is the flat thread id modulo the
//!   console's wave, not the host's lane. Every primitive slot is culled
//!   first and indices past the group's vertices are clamped, so the draw
//!   never reads a vertex outside the dispatch's scratch.
//! * **Dispatches counted in threads** ([`Options::thread_totals`]): the
//!   console runs only the threads within such a dispatch's counts, so its
//!   last group may launch fewer lanes than it holds; programs count the
//!   lanes they have (`s_bcnt1 exec`) and write one record per lane. The
//!   host runs whole groups, so the compute shader reads the counts x, y, z
//!   from user-data dwords [`HostShader::thread_totals`] on, and a lane
//!   whose thread (group id times group size plus its id in the group) lies
//!   past them writes no memory (stores, atomics, exports), and no lane
//!   mask read as a value (a lane count, a ballot, a reduction's lanes, a
//!   select by a mask) holds it: a whole-wave section that turns every lane
//!   on reads the value it seeded from the saved mask (none). Otherwise it
//!   loads, computes (carries included) and branches on its own values; a
//!   value it took from such a select or reduction is the console's, so a
//!   loop that tests one may run longer there, up to the loop limit. A
//!   branch the whole wave decides gives it no say.
//!
//! Entry points: [`translate`] (container bytes as the title passes them
//! at pipeline creation → [`HostShader`]), [`emit`] (the same with the
//! earlier stages already run). The root constants of each stage must
//! cover [`HostShader::user_data_dwords`]. Pipeline creation builds on
//! these types and the binding scheme: say so when changing them.

mod bitcode;
pub mod spirv;
#[cfg(all(test, windows))]
mod bvh_tests;
mod container;
#[cfg(all(test, windows))]
mod diff_tests;
#[cfg(all(test, windows))]
mod flow_tests;
#[cfg(all(windows, any(test, feature = "host")))]
pub mod host;
#[cfg(all(test, windows))]
mod handshake_tests;
#[cfg(all(test, windows))]
mod image_tests;
#[cfg(all(test, windows))]
mod lane_tests;
mod lockstep;
mod lower;
mod ordering;
#[cfg(test)]
mod ordering_tests;
mod flat;
pub use flat::{FLAT_COLOUR, flat_pixel_shader};
mod rect;
pub use rect::{rectangle_gs, right_angle};
mod mesh_vs;
pub use mesh_vs::{MeshVertexShader, mesh_limits, mesh_vertex_shader};
#[cfg(all(test, windows))]
mod memory_tests;
mod sampler;
#[cfg(all(test, windows))]
mod semantics_tests;
mod shader;
#[cfg(all(windows, feature = "testbed"))]
pub mod testbed;
mod unread;
#[cfg(all(test, windows))]
mod stride_tests;
#[cfg(all(test, windows))]
mod synthetic_tests;
#[cfg(windows)]
pub mod validator;
#[cfg(all(test, windows))]
mod valu_tests;
#[cfg(all(test, windows))]
mod waterfall_tests;
mod halves;
mod skips;
mod wave;

use crate::dxbc::{Container, FourCC};
use crate::native::{HwStage, NativeProgram, RootType};
use crate::{ShaderError, io, ir, resource, structure};

pub use sampler::StaticSampler;
pub use container::{group_threads, required_waves, with_bitcode};
pub use shader::{
    HEAP_SAMPLERS, MEMORY_DROPS_WRITES, MEMORY_SPACE, MEMORY_VIEWS, MESH_ELEMENT_BYTES, MESH_SPACE, ROOT_CBV_SPACE, SAMPLER_SPACE, USER_DATA_SPACE, VIEW_MARK_NONE,
    VIEW_MARKS, VIEW_READ_BITS, VIEW_STRIDES, VIEW_TABLE_HEADER, VIEW_WRITE_BITS, VIEW_WRITES,
};

/// [`loop_limit`] while none is named: each stage then has a lower limit of
/// its own (`lower::loop_bound`), under this one.
pub const DEFAULT_LOOP_LIMIT: u32 = lower::LOOP_LIMIT;

/// What a host's mesh stage takes of a program's outputs, in bytes
/// (D3D12; the validator's "vertex plus primitive output size"). A
/// program past it is made as compute ([`mesh_output_bytes`]).
pub const MESH_OUTPUT_BYTES: u32 = 32768;

/// A mesh program's outputs as the validator counts them against
/// [`MESH_OUTPUT_BYTES`]: four bytes for each component of each vertex
/// element times the vertex maximum, and of each primitive element times
/// the primitive maximum, both maxima rounded up to 32.
fn mesh_output_bytes(
    outputs: &[container::SigElement],
    prims: &[container::SigElement],
    ms: &crate::native::MeshIo,
) -> u32 {
    let components = |e: &[container::SigElement]| e.iter().map(|e| u32::from(e.cols)).sum::<u32>();
    4 * (components(outputs) * ms.max_vertices.next_multiple_of(32)
        + components(prims) * ms.max_primitives.next_multiple_of(32))
}

/// The loop limit setting. A named one is the iteration count after which
/// any stage's loop is left, per lane and per entry into the loop;
/// [`DEFAULT_LOOP_LIMIT`] stands for the stages' own limits.
///
/// With the `diagnostics` feature, `VICTORY_SHADER_LOOP_LIMIT` (decimal or
/// `0x` hex, at least 1) sets it instead. A loop that hits the limit in
/// every lane of a full-screen pass still runs for seconds (2^20 times a
/// 4K screen is about 10^13 iterations); a much lower limit shows whether
/// such loops are what makes a frame slow. The value is part of the
/// translation, so the shader cache must key on it (`victory-gpu`'s does).
pub fn loop_limit() -> u32 {
    static LIMIT: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        if cfg!(feature = "diagnostics") {
            parse_loop_limit(std::env::var("VICTORY_SHADER_LOOP_LIMIT").ok().as_deref())
        } else {
            lower::LOOP_LIMIT
        }
    })
}

/// With the `diagnostics` feature, `VICTORY_PROBE_PLAIN_SUBSTORES=1`: byte
/// and half stores to buffers become a plain load, merge and store of their
/// dword in place of a compare-exchange loop on it. Wrong where lanes
/// write one dword at once: it measures what that loop costs
/// (`docs/memory.md`).
/// Part of the translation, so the shader cache keys on it.
pub fn plain_substores() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        cfg!(feature = "diagnostics")
            && std::env::var("VICTORY_PROBE_PLAIN_SUBSTORES").is_ok_and(|v| v.trim() == "1")
    })
}

/// With the `diagnostics` feature, `VICTORY_PROBE_NO_LOCKSTEP=1`: the
/// barriers that keep two host waves of 32 in step for one console wave of
/// 64 (`lockstep`) are left out. Wrong where the halves exchange values: it
/// measures what keeping them in step costs. Part of the translation, so
/// the shader cache keys on it.
pub fn no_lockstep() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        cfg!(feature = "diagnostics")
            && std::env::var("VICTORY_PROBE_NO_LOCKSTEP").is_ok_and(|v| v.trim() == "1")
    })
}

/// `VICTORY_RAY_TRACING=off`, a quality setting: every
/// `image_bvh*_intersect_ray` misses without reading its node, so a
/// traversal ends at its root and the program shades as if nothing were
/// hit (ray-traced shadowing and occlusion gone), and the node tests'
/// emulation costs nothing. Anything else, or unset, keeps the console's
/// result. Part of the translation, so the shader cache keys on it. A
/// runner that reads the setting from its own configuration sets it first
/// ([`set_ray_tracing`]).
pub fn no_rays() -> bool {
    *NO_RAYS.get_or_init(|| std::env::var("VICTORY_RAY_TRACING").is_ok_and(|v| v.trim() == "off"))
}

static NO_RAYS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Sets the ray tracing setting ([`no_rays`]) before anything translates;
/// false where it was read already (a later call changes nothing).
pub fn set_ray_tracing(on: bool) -> bool {
    NO_RAYS.set(!on).is_ok()
}

/// `VICTORY_PROBE_EXCHANGE_BARRIERS` (diagnostics builds): how many of the
/// two barriers an exchange between host waves keeps (`lower::exchange`),
/// 2 when unset. 1 drops the one after the reads, 0 both: the exchanges then
/// race, so a run with it measures what the barriers cost, never a
/// picture. Part of the translation, so the shader cache keys on it.
pub fn exchange_barriers() -> u8 {
    static N: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        if !cfg!(feature = "diagnostics") {
            return 2;
        }
        match std::env::var("VICTORY_PROBE_EXCHANGE_BARRIERS").as_deref().map(str::trim) {
            Ok("0") => 0,
            Ok("1") => 1,
            _ => 2,
        }
    })
}

/// `VICTORY_SHADER_LOOP_LIMIT`'s value; the default when it is unset,
/// unreadable or 0. Pure, for testing.
fn parse_loop_limit(value: Option<&str>) -> u32 {
    let parsed = value
        .map(str::trim)
        .and_then(|v| match v.strip_prefix("0x") {
            Some(hex) => u32::from_str_radix(hex, 16).ok(),
            None => v.parse().ok(),
        });
    match parsed {
        Some(n) if n > 0 => n,
        _ => lower::LOOP_LIMIT,
    }
}

/// A translated shader and what the host binds for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostShader {
    /// The stage the host runs the DXIL as: a mesh program made as compute
    /// is `Cs`.
    pub stage: HwStage,
    /// The DXIL container, hashed as D3D12 expects.
    pub dxil: Vec<u8>,
    /// The user-data dwords the shader reads.
    pub user_data: Vec<UserData>,
    /// Immediate samplers: the four sampler words of `s<n>`.
    pub samplers: Vec<[u32; 4]>,
    /// The same samplers decoded, `s<n>` at position n: the static sampler
    /// descriptions the host's root signature declares.
    pub static_samplers: Vec<StaticSampler>,
    /// Root CBVs the shader reads: root parameter indices, each bound as
    /// `b<index>` in [`ROOT_CBV_SPACE`].
    pub root_cbvs: Vec<u8>,
    /// Root SRVs (raw buffers) the host binds as root descriptors: `t<index>`
    /// in [`ROOT_CBV_SPACE`] (the host's own tables, and title root SRVs in
    /// programs using title memory; others are views, module notes).
    pub root_srvs: Vec<u8>,
    /// Root UAVs (raw buffers) the host binds as root descriptors:
    /// `u<index>` in [`ROOT_CBV_SPACE`] (likewise).
    pub root_uavs: Vec<u8>,
    /// Whether the shader reads title memory at addresses it computes: the
    /// host binds the page table `t0` in [`MEMORY_SPACE`] (module notes,
    /// "Title memory").
    pub memory: bool,
    /// Whether the host binds the page bitmap `u0` in [`MEMORY_SPACE`]
    /// (pages written and pages missed): whenever [`HostShader::memory`].
    pub memory_writes: bool,
    /// Whether it reads buffer views' title addresses from their
    /// descriptors: the host binds the view addresses `t1` in
    /// [`MEMORY_SPACE`] (module notes, "Title memory").
    pub view_addresses: bool,
    /// Whether it takes descriptors from the resource heap at indices it
    /// computes (root type 5, not through a table): the host cannot tell
    /// which views it reads, so every view in the heap must be current.
    pub heap: bool,
    /// Whether some of those are unordered access views: it may write
    /// through any of the heap's.
    pub heap_writes: bool,
    /// Whether it marks the pages it writes through buffer views: the host
    /// binds the view-mark table `t`[`VIEW_MARKS`] and the bitmap
    /// `u`[`VIEW_WRITES`] in [`MEMORY_SPACE`] (module notes, "Write
    /// marks").
    pub view_marks: bool,
    /// Why a compute program asks the host for waves of 64: what stops it
    /// running as two halves (`emit/halves.rs`). For logs and the census.
    pub wave64_why: Option<String>,
    /// Made with [`Options::thread_totals`]: the user-data dword from which
    /// the host puts the dispatch's thread counts x, y and z (module notes,
    /// "Dispatches counted in threads").
    pub thread_totals: Option<u32>,
}

impl HostShader {
    /// Size of the user-data buffer the shader declares, in dwords (a
    /// multiple of 4; 0 when it reads none). Root constants must cover it.
    pub fn user_data_dwords(&self) -> u32 {
        let n = self
            .user_data
            .iter()
            .map(|u| u.index + 1)
            .chain(self.thread_totals.map(|at| at + THREAD_TOTALS))
            .max()
            .unwrap_or(0);
        n.next_multiple_of(4)
    }
}

/// Dwords of a dispatch's thread counts in the user data
/// ([`HostShader::thread_totals`]): x, y, z.
pub const THREAD_TOTALS: u32 = 3;

/// [`UserData::dword`] of a root descriptor's entry that takes the heap
/// index of the host's raw SRV of it (module notes, "Root SRVs and root
/// UAVs"); dwords 0 and 1 are its address (programs using title memory).
pub const ROOT_SRV_VIEW: u32 = 2;
/// As [`ROOT_SRV_VIEW`], for the raw UAV of a root UAV.
pub const ROOT_UAV_VIEW: u32 = 3;
/// [`UserData::dword`] of a root descriptor's entry that takes its
/// address's byte offset in the view [`ROOT_SRV_VIEW`] or [`ROOT_UAV_VIEW`]
/// names.
pub const ROOT_VIEW_OFFSET: u32 = 4;

/// One dword of user data and the root parameter that fills it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserData {
    /// Dword in the user-data buffer (the console's user-data index).
    pub index: u32,
    /// Root parameter index in the title's root signature.
    pub slot: u8,
    /// `Constants`, `Table` or `Descriptor` (see the module notes for the
    /// value).
    pub root: RootType,
    /// Dword within the parameter; for a root descriptor
    /// [`ROOT_SRV_VIEW`], [`ROOT_UAV_VIEW`] or [`ROOT_VIEW_OFFSET`] name
    /// its view's heap index or its offset in that view instead.
    pub dword: u32,
}

/// How a translation is made.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Options {
    /// Writes through buffer views mark the pages they write (module notes,
    /// "Write marks"); the host must then bind the view-mark table and the
    /// bitmap ([`HostShader::view_marks`]).
    pub view_marks: bool,
    /// Descriptors taken from the resource heap at computed indices mark
    /// their host slot as read (module notes, "Read marks"); like write
    /// marks, the host binds the bitmap ([`HostShader::view_marks`]).
    pub view_reads: bool,
    /// Diagnostics (the replay's `--picked`): every handle made from the
    /// resource heap marks the host slot it is made from (an atomic each
    /// time), whatever chose it: tables, control flow, loops, each lane's
    /// own. The host's own uses of the marks do without.
    pub view_reads_all: bool,
    /// Sampling with a least-level clamp (D3D12 TiledResources tier 2 or
    /// better). Without it `image_sample_d_cl` is refused.
    pub min_lod_clamp: bool,
    /// A mesh program is made as a compute shader writing its vertices and
    /// triangles (module notes, "Mesh shaders as compute"), for hosts
    /// without mesh shaders; a program past what a host's mesh stage takes
    /// ([`crate::native::MeshIo::beyond_host`], [`MESH_OUTPUT_BYTES`]) is
    /// made as compute whatever the host has. Other stages are unchanged.
    pub mesh_as_compute: bool,
    /// The host runs waves of 64 (`caps::wave64_native`): a console wave of
    /// 64 is asked for as such. Left off, a program that can be placed runs as
    /// two waves of 32, which a host without waves of 64 needs and any host
    /// with 32 runs.
    pub wave64_native: bool,
    /// A compute program is made for dispatches counted in threads (module
    /// notes, "Dispatches counted in threads"); other stages are unchanged.
    pub thread_totals: bool,
    /// The host has no `SV_Barycentrics` (`caps::barycentrics`): a barycentric
    /// register is not loaded from it for code that reads the register as a
    /// number. Such a read has no host value; the program is made where no
    /// lane that reads it exists (the proofs that serve other values with no
    /// DXIL form, `unread.rs`) and refused where one may.
    pub no_barycentrics: bool,
    /// Diagnostics: stores and atomics through root views that are title
    /// memory, at least [`STORE_PROBE_FAR`] bytes past their view's address,
    /// are recorded in the bitmap of written pages ([`MEMORY_SPACE`] `u0`),
    /// from this byte on ([`STORE_PROBE_BYTES`]; the host makes every such
    /// bitmap that long, as a root view has no bounds).
    pub store_probe: Option<StoreProbe>,
    /// Diagnostics: one lane's trace. Each register value an instruction
    /// writes, of the lane [`ValueProbe`] names, is recorded in order in
    /// the views' written-pages bitmap (`u1` in [`MEMORY_SPACE`]) from
    /// [`VALUE_PROBE_AT`] on: the replay's `--values` binds a buffer of its
    /// own there, one area per lane.
    pub value_probe: Option<ValueProbes>,
}

/// The lane [`Options::value_probe`] follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueProbe {
    /// A pixel program's lane at this pixel (whole pixels of `SV_Position`).
    Pixel { x: u32, y: u32 },
    /// A compute lane: its group and its host thread's flat index in it.
    Thread { group: [u32; 3], thread: u32 },
}

/// The lanes [`Options::value_probe`] follows, at most [`VALUE_PROBE_LANES`]:
/// lane `k` records in the area [`value_probe_area`]`(k)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValueProbes {
    lanes: [ValueProbe; VALUE_PROBE_LANES],
    count: usize,
}

impl ValueProbes {
    /// These lanes; `None` for none or more than [`VALUE_PROBE_LANES`].
    pub fn new(lanes: &[ValueProbe]) -> Option<Self> {
        if lanes.is_empty() || lanes.len() > VALUE_PROBE_LANES {
            return None;
        }
        let mut all = [lanes[0]; VALUE_PROBE_LANES];
        all[..lanes.len()].copy_from_slice(lanes);
        Some(ValueProbes { lanes: all, count: lanes.len() })
    }

    /// The one lane alone.
    pub fn one(lane: ValueProbe) -> Self {
        Self::new(&[lane]).expect("one lane")
    }

    pub fn lanes(&self) -> &[ValueProbe] {
        &self.lanes[..self.count]
    }
}

/// The most lanes [`Options::value_probe`] follows at once.
pub const VALUE_PROBE_LANES: usize = 16;

/// Where lane `k` of [`Options::value_probe`] records.
pub const fn value_probe_area(k: usize) -> u32 {
    VALUE_PROBE_AT + VALUE_PROBE_BYTES * k as u32
}

/// Where [`Options::value_probe`] records: past both bit ranges of the
/// bitmap. Its first record holds the number of records asked for; each
/// after it, four dwords: the instruction's place in the program, the
/// register ([`VALUE_PROBE_SCALAR`] set: scalar), its value, and the
/// write's number in the instruction. Each lane has an area of
/// [`VALUE_PROBE_BYTES`], the first from here.
pub const VALUE_PROBE_AT: u32 = (VIEW_WRITE_BITS + VIEW_READ_BITS) / 8;
/// Bytes of one record of [`Options::value_probe`].
pub const VALUE_PROBE_RECORD: u32 = 16;
/// The most records [`Options::value_probe`] keeps (the count goes on).
pub const VALUE_PROBE_RECORDS: u32 = 1 << 16;
/// Bytes of the area [`Options::value_probe`] writes to.
pub const VALUE_PROBE_BYTES: u32 = VALUE_PROBE_RECORD * (VALUE_PROBE_RECORDS + 1);
/// In a [`Options::value_probe`] record: the register is a scalar one.
pub const VALUE_PROBE_SCALAR: u32 = 0x100;

/// Diagnostics written into a translated program ([`Options::store_probe`]):
/// both kinds of record go to the same area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreProbe {
    /// The area's first byte in the bitmap of written pages.
    pub at: u32,
    /// Far stores are recorded.
    pub stores: bool,
    /// Instruction places (byte offsets in the program; `u32::MAX`: none):
    /// where the group's first host thread runs one, a record of the place,
    /// [`PLACE_RECORD`], its first two register operands, the group, the
    /// thread and its next two operands (`VICTORY_PROBE_PLACES`).
    pub places: [u32; 4],
    /// Compute loops are counted (`VICTORY_PROBE_LOOPS`): a lane past
    /// [`LOOP_PROBE_FROM`] iterations of one loop raises the area's dword
    /// [`LOOP_PROBE_MAX`] to its count, and one that reaches the loop's limit
    /// adds 1 to the dword [`LOOP_PROBE_CUT`].
    pub loops: bool,
}

/// Iterations of one loop after which [`StoreProbe::loops`] notes a lane.
pub const LOOP_PROBE_FROM: u32 = 255;
/// The dword of the probe area holding the most iterations a lane noted.
pub const LOOP_PROBE_MAX: u32 = 6;
/// The dword of the probe area counting lanes stopped by a loop's limit.
pub const LOOP_PROBE_CUT: u32 = 5;

/// The second dword of a [`StoreProbe::places`] record (no store's offset is
/// this, as the far ones are below 2^32 - 1 past their view).
pub const PLACE_RECORD: u32 = u32::MAX;

/// How far past its view's address [`Options::store_probe`] records a store.
pub const STORE_PROBE_FAR: u32 = 1 << 24;
/// Bytes of one record of [`Options::store_probe`], eight dwords: the
/// instruction's place in the program, the offset, the address it is added
/// to (low dword, high dword), the group's x, the host thread's flat
/// index in it, two zeros. The first holds only the number of records asked for
/// and, from its second dword, how often each of [`StoreProbe::places`] was
/// reached.
pub const STORE_PROBE_RECORD: u32 = 32;
/// Bytes of the area [`Options::store_probe`] writes to.
pub const STORE_PROBE_BYTES: u32 = 512 * STORE_PROBE_RECORD;

/// Whether the host shader `dxil` computes in double precision, which a host
/// without `Caps::doubles` cannot run.
pub fn uses_doubles(dxil: &[u8]) -> bool {
    features(dxil) & 1 != 0
}

/// Whether the host shader `dxil` reads `SV_Barycentrics`, which a host
/// without `Caps::barycentrics` cannot run.
pub fn uses_barycentrics(dxil: &[u8]) -> bool {
    features(dxil) & 0x2_0000 != 0
}

/// The feature bits a container asks of its host (`SFI0`).
fn features(dxil: &[u8]) -> u64 {
    let container = Container::parse(dxil).ok();
    let part = container.as_ref().and_then(|c| c.part(FourCC(*b"SFI0")));
    let bytes = part.and_then(|p| p.data.get(..8)?.try_into().ok());
    bytes.map_or(0, u64::from_le_bytes)
}

/// Translates the vertex, pixel, compute or mesh program of a console
/// shader container, without write marks.
pub fn translate(container: &[u8]) -> Result<HostShader, ShaderError> {
    translate_with(container, Options::default())
}

/// Translates a compute shader container directly to SPIR-V 1.5 with
/// `PhysicalStorageBuffer64` for native Vulkan execution, bypassing DXIL.
pub fn translate_compute_spirv(container: &[u8]) -> Result<spirv::SpirvShader, ShaderError> {
    translate_spirv(container, HwStage::Cs, true)
}

/// Translates a vertex shader container directly to SPIR-V 1.5 with
/// `PhysicalStorageBuffer64` for native Vulkan execution, bypassing DXIL.
pub fn translate_vertex_spirv(container: &[u8]) -> Result<spirv::SpirvShader, ShaderError> {
    translate_spirv(container, HwStage::Vs, true)
}

/// Translates a pixel shader container directly to SPIR-V 1.5 with
/// `PhysicalStorageBuffer64` for native Vulkan execution, bypassing DXIL.
pub fn translate_pixel_spirv(container: &[u8]) -> Result<spirv::SpirvShader, ShaderError> {
    translate_spirv(container, HwStage::Ps, true)
}

/// Translates a GFX10 mesh shader container directly to SPIR-V 1.5 (`MeshEXT`).
pub fn translate_mesh_spirv(container: &[u8]) -> Result<spirv::SpirvShader, ShaderError> {
    translate_spirv(container, HwStage::Ms, true)
}

/// Translates the container's `stage` program (compute, vertex, pixel or
/// mesh) to SPIR-V 1.5. `check_cfg: false` skips the in-process
/// structured-CFG check ([`spirv::emit_unchecked`]): for tools that hand the
/// module to `spirv-val`, never for a driver.
pub fn translate_spirv(
    container: &[u8],
    stage: HwStage,
    check_cfg: bool,
) -> Result<spirv::SpirvShader, ShaderError> {
    let c = Container::parse(container)?;
    let dxil = c
        .part(FourCC::DXIL)
        .or(c.part(FourCC::ACCC))
        .ok_or(ShaderError::Malformed("no DXIL part"))?;
    let native = crate::native_programs(dxil.data)?
        .into_iter()
        .find(|p| p.stage == stage)
        .ok_or(ShaderError::Unsupported {
            offset: 0,
            what: match stage {
                HwStage::Cs => "a container without a compute program",
                HwStage::Vs => "a container without a vertex program",
                HwStage::Ps => "a container without a pixel program",
                HwStage::Ms => "a container without a mesh program",
                _ => "a stage SPIR-V does not emit",
            },
        })?;
    let (sstage, vs_inputs) = match (&native.io, stage) {
        (crate::native::StageIo::Cs(cs), HwStage::Cs) => (
            spirv::SpirvStage::Compute {
                local_size: cs.threads,
            },
            &[][..],
        ),
        (_, HwStage::Cs) => {
            return Err(ShaderError::Unsupported {
                offset: 0,
                what: "compute program without StageIo::Cs",
            });
        }
        (crate::native::StageIo::Vs { inputs, .. }, HwStage::Vs) => {
            (spirv::SpirvStage::Vertex, inputs.as_slice())
        }
        (_, HwStage::Vs) => (spirv::SpirvStage::Vertex, &[][..]),
        (_, HwStage::Ps) => (spirv::SpirvStage::Pixel, &[][..]),
        (crate::native::StageIo::Ms(ms), HwStage::Ms) => (
            spirv::SpirvStage::Mesh {
                local_size: [ms.threads.max(1), 1, 1],
                max_vertices: ms.max_vertices.max(1),
                max_primitives: ms.max_primitives.max(1),
            },
            &[][..],
        ),
        (_, HwStage::Ms) => (
            spirv::SpirvStage::Mesh {
                local_size: [64, 1, 1],
                max_vertices: 64,
                max_primitives: 64,
            },
            &[][..],
        ),
        _ => {
            return Err(ShaderError::Unsupported {
                offset: 0,
                what: "a stage SPIR-V does not emit",
            });
        }
    };
    let (p, _st) = crate::range::build(&native.patched_code(), native.wave64, native.vgprs)?;
    if check_cfg {
        spirv::emit_checked_stage(&p, sstage, vs_inputs)
    } else {
        spirv::emit_unchecked(&p, sstage, vs_inputs)
    }
}

/// [`translate`] made as `options` say.
pub fn translate_with(container: &[u8], options: Options) -> Result<HostShader, ShaderError> {
    let c = Container::parse(container)?;
    let dxil = c
        .part(FourCC::DXIL)
        .or(c.part(FourCC::ACCC))
        .ok_or(ShaderError::Malformed("no DXIL part"))?;
    let native = crate::native_programs(dxil.data)?
        .into_iter()
        .find(|p| {
            matches!(
                p.stage,
                HwStage::Vs | HwStage::Ps | HwStage::Cs | HwStage::Ms
            )
        })
        .ok_or(ShaderError::Unsupported {
            offset: 0,
            what: "a container without a vertex, pixel, compute or mesh program",
        })?;
    // Structurisation first: tracing per-lane descriptors needs it (its
    // failure is reported after the earlier stages').
    let (p, st) = crate::range::build(&native.patched_code(), native.wave64, native.vgprs)?;
    let res = resource::track(&p, &native.layout, native.stage, st.as_ref().ok())?;
    let io = io::raise(&p, &native)?;
    let st = st?;
    emit_with(&c, &native, &p, &st, &io, &res, options)
}

/// Emits a program whose earlier stages already ran, without write marks.
pub fn emit(
    c: &Container,
    native: &NativeProgram,
    p: &ir::Program,
    st: &structure::Structured,
    io: &io::Io,
    res: &resource::Resources,
) -> Result<HostShader, ShaderError> {
    emit_with(c, native, p, st, io, res, Options::default())
}

/// The form in which two host waves follow the console's wave through every
/// branch ([`structure::wave_flow`]), for a compute program that is otherwise
/// refused: where a group is one console wave, or several in a program module
/// [`lower::linear`] supports.
/// `None` where that does not apply.
fn together(
    native: &NativeProgram,
    p: &ir::Program,
) -> Option<Result<structure::Structured, ShaderError>> {
    let crate::native::StageIo::Cs(cs) = &native.io else {
        return None;
    };
    if !native.wave64
        || cs.threads.iter().product::<u32>() > 64 && lower::linear::supports(p).is_err()
    {
        return None;
    }
    Some(structure::wave_flow(p))
}

/// [`emit`] made as `options` say. A program no form below translates is
/// made once more with the longer proofs that a lane reads nothing of a join
/// (module `unread`): a proof that holds changes which form is taken, so no
/// program the shorter ones translate may see them.
pub fn emit_with(
    c: &Container,
    native: &NativeProgram,
    p: &ir::Program,
    st: &structure::Structured,
    io: &io::Io,
    res: &resource::Resources,
    options: Options,
) -> Result<HostShader, ShaderError> {
    let forms = |long| emit_forms(c, native, p, st, io, res, options, long);
    // The last attempt decides the refusal: its reason is the one.
    forms(false).or_else(|_| forms(true))
}

/// [`emit_with`] with the longer proofs or without (`long_proofs`). A program
/// of waves of 64 that still asks the host for them is made once more with the
/// skips left out that keep a host wave from exchanging with its partner
/// (module `skips`), and that is kept if it asks for no more than 32 lanes.
#[allow(clippy::too_many_arguments)]
fn emit_forms(
    c: &Container,
    native: &NativeProgram,
    p: &ir::Program,
    st: &structure::Structured,
    io: &io::Io,
    res: &resource::Resources,
    options: Options,
    long_proofs: bool,
) -> Result<HostShader, ShaderError> {
    let mut first = emit_once(c, native, p, st, io, res, options, long_proofs);
    let needs64 = |s: &HostShader| {
        s.stage == HwStage::Cs && required_waves(&s.dxil).is_some_and(|(least, _)| least > 32)
    };
    if native.wave64 && native.stage == HwStage::Cs && first.as_ref().is_ok_and(needs64) {
        let skips = skips::find(p);
        if !skips.is_empty() {
            let mut alt = native.clone();
            alt.code = skips::leave_out(&native.code, &skips);
            let again = || -> Result<HostShader, ShaderError> {
                let (p, st) = crate::range::build(&alt.patched_code(), alt.wave64, alt.vgprs)?;
                let res = resource::track(&p, &alt.layout, alt.stage, st.as_ref().ok())?;
                let io = io::raise(&p, &alt)?;
                emit_once(c, &alt, &p, &st?, &io, &res, options, long_proofs)
            };
            match again() {
                Ok(s) if !needs64(&s) => return Ok(s),
                // This attempt decides the refusal: its reason is the one.
                Ok(s) => {
                    if let Ok(first) = &mut first {
                        first.wave64_why = s.wave64_why;
                    }
                }
                Err(_) => {}
            }
        }
    }
    // Last, so that no program the host takes already changes.
    if !options.wave64_native
        && first.as_ref().is_ok_and(needs64)
        && let Some(together) = together(native, p)
    {
        let form = |st| emit_once(c, native, p, &st, io, res, options, long_proofs);
        let why = match together.and_then(form) {
            Ok(s) if !needs64(&s) => return Ok(s),
            Ok(s) => s.wave64_why,
            Err(e) => Some(format!("with both halves together: {e}")),
        };
        // The last attempt decides the refusal: its reason is the one.
        if let (Ok(first), Some(why)) = (&mut first, why) {
            first.wave64_why = Some(why);
        }
    }
    first
}

#[allow(clippy::too_many_arguments)]
fn emit_once(
    c: &Container,
    native: &NativeProgram,
    p: &ir::Program,
    st: &structure::Structured,
    io: &io::Io,
    res: &resource::Resources,
    options: Options,
    long_proofs: bool,
) -> Result<HostShader, ShaderError> {
    let sig = |fourcc| -> Result<Vec<container::SigElement>, ShaderError> {
        match c.part(fourcc) {
            Some(part) => signature(part.data),
            None => Ok(Vec::new()),
        }
    };
    let pixel = native.stage == HwStage::Ps;
    let mut inputs = sig(FourCC::ISG1)?;
    let mut outputs = sig(FourCC::OSG1)?;
    // Interpolation as DXC declares it by default; pixel inputs that are
    // read get the mode their barycentrics say.
    let interpolated = if pixel { &mut inputs } else { &mut outputs };
    for e in interpolated {
        e.interp = default_interp(e.kind, e.comp);
    }
    // With a conservative depth output (SV_DepthLessEqual, GreaterEqual) DXIL
    // wants the position centroid (or per sample), as DXC declares it then.
    if pixel && outputs.iter().any(|e| matches!(e.kind, 18 | 19)) {
        for e in inputs.iter_mut().filter(|e| e.kind == 3) {
            e.interp = 5;
        }
    }
    // Per-primitive outputs are constant. The console never exports a
    // primitive id or cull flag a mesh shader writes (it culls with the
    // primitive export), so those rows are left out.
    let mut prims = sig(FourCC::PSG1)?;
    prims.retain(|e| !matches!(e.kind, 10 | 30));
    for e in &mut prims {
        e.interp = 1;
    }
    // A mesh program past what a host's mesh stage takes is made as
    // compute whatever the options say (`MeshIo::beyond_host`, and the
    // output budget, `mesh_output_bytes`): no host runs it as a mesh
    // shader. Per-primitive outputs are refused.
    let mesh_compute = native.stage == HwStage::Ms
        && (options.mesh_as_compute
            || matches!(&native.io, crate::native::StageIo::Ms(ms)
                if ms.beyond_host()
                    || mesh_output_bytes(&outputs, &prims, ms) > MESH_OUTPUT_BYTES));
    if mesh_compute && !prims.is_empty() {
        return Err(ShaderError::Unsupported {
            offset: 0,
            what: "per-primitive outputs of a mesh shader made as compute",
        });
    }
    // A mesh group's id arrives multiplied by max(threads, vertices,
    // primitives) (the code divides by that); the thread count is in PSV0
    // from runtime info version 2 on.
    // shortcut: older containers fall back to the group's lane count, right
    // when the HLSL group fills its waves (the title's do).
    let mesh_stride = match &native.io {
        crate::native::StageIo::Ms(ms) => {
            let psv = c.part(FourCC::PSV0).map(|p| p.data);
            let threads = psv
                .filter(|d| crate::dxbc::u32_at(d, 0).is_ok_and(|n| n >= 48))
                .and_then(|d| crate::dxbc::u32_at(d, 4 + 36).ok());
            threads.map_or(ms.threads, |t| {
                t.max(ms.max_vertices).max(ms.max_primitives)
            })
        }
        _ => 0,
    };
    let lowered = |io: &io::Io| {
        let with = |st: &structure::Structured, res: &resource::Resources| {
            let parts = lower::Parts {
                native,
                p,
                st,
                io,
                res,
                inputs: inputs.clone(),
                outputs: outputs.clone(),
                prims: prims.clone(),
                mesh_stride,
                view_marks: options.view_marks,
                view_reads: options.view_reads || options.view_reads_all,
                view_reads_all: options.view_reads_all,
                min_lod_clamp: options.min_lod_clamp,
                mesh_compute,
                wave64_native: options.wave64_native,
                thread_totals: options.thread_totals,
                store_probe: options.store_probe,
                value_probe: options.value_probe,
            };
            lower::lower_with(&parts, long_proofs)
        };
        match with(st, res) {
            // Discarded lanes kept on as helpers can read what no surviving
            // lane does (a register only killed lanes skipped writing); such a
            // program kills them as the console does (`structure::killing`).
            Err(_) if !st.discards.is_empty() => {
                let st = structure::killing(p)?;
                let res = resource::track(p, &native.layout, native.stage, Some(&st))?;
                with(&st, &res)
            }
            l => l,
        }
    };
    let l = match lowered(io) {
        // A register that holds barycentrics reaches more than an
        // interpolation: only then is the host asked for them.
        Err(ShaderError::Unsupported { what: "barycentrics read directly", .. }) if !options.no_barycentrics => {
            let mut io = io.clone();
            io.barycentrics = io::direct_barycentrics(p, &io);
            lowered(&io)?
        }
        l => l?,
    };
    Ok(HostShader {
        // The stage the host runs: a mesh program made as compute is one.
        stage: if mesh_compute { HwStage::Cs } else { native.stage },
        dxil: l.dxil,
        user_data: l.user_data,
        static_samplers: l
            .samplers
            .iter()
            .enumerate()
            .map(|(n, &w)| {
                let mut s = StaticSampler::from_words(w);
                if l.cmp_samplers >> n & 1 != 0 {
                    s.filter |= 0x80;
                }
                s
            })
            .collect(),
        samplers: l.samplers,
        root_cbvs: l.root_cbvs,
        root_srvs: l.root_srvs,
        root_uavs: l.root_uavs,
        memory: l.memory,
        memory_writes: l.memory_writes,
        view_addresses: l.view_addresses,
        heap: l.heap,
        heap_writes: l.heap_writes,
        view_marks: l.view_marks,
        wave64_why: l.wave64_why,
        thread_totals: l.thread_totals,
    })
}

/// The interpolation mode DXC declares by default for an element of this
/// semantic kind and component type.
fn default_interp(kind: u8, comp: u8) -> u8 {
    match (kind, comp) {
        (3, _) => 4,
        // Constant, as DXC declares it (the AMD compiler crashed on a
        // front face without a mode).
        (13, _) => 1,
        (0 | 6 | 7, 9) => 2,
        (0, _) => 1,
        _ => 0,
    }
}

/// The rows of an `ISG1`/`OSG1` part.
fn signature(part: &[u8]) -> Result<Vec<container::SigElement>, ShaderError> {
    use crate::dxbc::u32_at;
    let count = u32_at(part, 0)? as usize;
    let base = u32_at(part, 4)? as usize;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let at = base + 32 * i;
        let name_at = u32_at(part, at + 4)? as usize;
        let name = part
            .get(name_at..)
            .and_then(|s| s.split(|&b| b == 0).next())
            .ok_or(ShaderError::Malformed("signature name out of bounds"))?;
        let mask = *part
            .get(at + 24)
            .ok_or(ShaderError::Malformed("truncated"))?;
        if u32_at(part, at + 28)? != 0 {
            return Err(ShaderError::Unsupported {
                offset: 0,
                what: "a minimum-precision signature element",
            });
        }
        if u32_at(part, at)? != 0 {
            return Err(ShaderError::Unsupported {
                offset: 0,
                what: "a signature element of another stream",
            });
        }
        let kind = match u32_at(part, at + 12)? {
            0 => 0,
            1 => 3,
            2 => 6,
            3 => 7,
            4 => 4,
            5 => 5,
            6 => 1,
            7 => 10,
            8 => 2,
            9 => 13,
            10 => 12,
            64 => 16,
            65 => 17,
            66 => 14,
            67 => 19,
            68 => 18,
            69 => 20,
            70 => 15,
            25 => 30, // cull primitive
            _ => {
                return Err(ShaderError::Unsupported {
                    offset: 0,
                    what: "a system value in the signature",
                });
            }
        };
        // 16-bit elements are declared 32-bit; reading or writing one
        // converts (16-bit values travel packed on the console).
        let raw = u32_at(part, at + 16)?;
        let comp = match (kind, raw) {
            // DXIL declares the front face a uint (the validator insists).
            (13, _) => 5,
            (_, 1 | 4) => 5,
            (_, 2 | 5) => 4,
            (_, 3 | 6) => 9,
            (_, c) => {
                return Err(ShaderError::Unsupported {
                    offset: 0,
                    what: match c {
                        0 => "a signature element of unknown type",
                        _ => "a 64-bit signature element",
                    },
                });
            }
        };
        let register = u32_at(part, at + 20)?;
        out.push(container::SigElement {
            name: String::from_utf8_lossy(name).into_owned(),
            index: u32_at(part, at + 8)?,
            kind,
            comp,
            interp: 0,
            row: (register != u32::MAX).then_some(register),
            col: mask.trailing_zeros().min(3) as u8,
            cols: mask.count_ones().max(1) as u8,
            usage: 0,
            half: (4..=6).contains(&raw),
        });
    }
    Ok(out)
}

/// The input semantics of a shader container: (semantic name, semantic
/// index, signature row) of the arbitrary (non-system-value) elements, in
/// signature order. The row is the `Location` the SPIR-V generator assigns
/// that semantic (one `Location` per row), so a `D3D12_INPUT_ELEMENT_DESC`
/// of the same name and index binds there.
pub fn vs_input_semantics(container: &[u8]) -> Result<Vec<(String, u32, u32)>, ShaderError> {
    let c = Container::parse(container)?;
    let Some(part) = c.part(FourCC::ISG1) else {
        return Ok(Vec::new());
    };
    Ok(signature(part.data)?
        .into_iter()
        .filter(|e| e.kind == 0)
        .filter_map(|e| e.row.map(|row| (e.name, e.index, row)))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::bitcode::Attr;
    use super::lower::LOOP_LIMIT;
    use super::parse_loop_limit;

    #[test]
    fn the_loop_limit_switch_parses_or_falls_back() {
        assert_eq!(parse_loop_limit(None), LOOP_LIMIT);
        assert_eq!(parse_loop_limit(Some("4096")), 4096);
        assert_eq!(parse_loop_limit(Some(" 0x1000 ")), 4096);
        assert_eq!(parse_loop_limit(Some("1")), 1);
        for bad in ["", "0", "-5", "lots", "0x", "4294967296"] {
            assert_eq!(parse_loop_limit(Some(bad)), LOOP_LIMIT, "{bad:?}");
        }
    }
    use super::container::SigElement;
    use super::shader::Shader;
    use super::*;
    use crate::native::{ComputeIo, StageIo};

    /// A pixel shader writing SV_StencilRef (channel y of `exp mrtz`).
    /// DXC sets ShaderFlags.StencilRef (bit 11) for a pixel shader whose
    /// output signature has SV_StencilRef, and the feature bit
    /// D3D_SHADER_FEATURE_STENCIL_REF (0x200) in SFI0; the validator checks
    /// both against the module.
    #[test]
    fn a_stencil_export_declares_the_stencil_ref_feature() {
        let words = [
            0x7E00_02F2u32, // v_mov_b32 v0, 1.0
            0x7E02_0285,    // v_mov_b32 v1, 5
            0xF800_1883,
            0x0000_0100, // exp mrtz v0, v1, off, off done vm
            0xBF81_0000,
        ];
        let native = NativeProgram {
            stage: HwStage::Ps,
            wave64: false,
            vgprs: 2,
            layout: vec![],
            used: vec![],
            io: StageIo::Ps {
                inputs: vec![],
                input_addr: 0,
                db_shader_control: 0,
                patches: vec![],
            },
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let el = |name: &str, kind, comp| SigElement {
            name: name.into(),
            index: 0,
            kind,
            comp,
            interp: 0,
            row: None,
            col: 0,
            cols: 1,
            usage: 1,
            half: false,
        };
        let osg1 =
            container::signature(&[el("SV_Depth", 17, 9), el("SV_StencilRef", 20, 5)], false);
        let bytes = crate::dxbc::build(&[(FourCC::OSG1, &osg1)]);
        let c = Container::parse(&bytes).unwrap();
        let p = ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
        let st = structure::structure(&p).unwrap();
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let io = io::raise(&p, &native).unwrap();
        let out = emit(&c, &native, &p, &st, &io, &res).unwrap();
        // dxil.dll, where there is one, checks the flags against the module.
        #[cfg(windows)]
        if let Ok(mut v) = super::validator::Validator::load(
            super::validator::Validator::default_path().as_deref(),
        ) {
            v.validate(&mut out.dxil.clone()).unwrap();
        }
        let host = Container::parse(&out.dxil).unwrap();
        let sfi0 = host.part(FourCC::SFI0).unwrap().data;
        let features = u64::from_le_bytes(sfi0.try_into().unwrap());
        assert_ne!(features & 0x200, 0, "SFI0 {features:#x}: no StencilRef");
    }

    /// A compute program may sample with implicit derivatives. Validator 1.6
    /// refuses that, so such a program asks for 1.8.
    #[test]
    fn a_compute_program_with_implicit_derivatives_validates() {
        let words = [
            0xBE81_0380u32, // s_mov_b32 s1, 0
            0xF40C_0000,
            0xFA00_0000, // s_load_dwordx8 s[0:7], s[0:1], null
            0xBE88_0380, // s_mov_b32 s8, 0
            0xBE89_0380, // s_mov_b32 s9, 0
            0xBE8A_0380, // s_mov_b32 s10, 0
            0xBE8B_0380, // s_mov_b32 s11, 0
            0x7E02_02F0, // v_mov_b32 v1, 0.5 (u)
            0x7E04_02F0, // v_mov_b32 v2, 0.5 (v)
            0xBF8C_0070, // s_waitcnt vmcnt(0) lgkmcnt(0)
            0xF080_0108,
            0x0040_0301, // image_sample v3, v[1:2], s[0:7], s[8:11]
            0xBF8C_3F70, // s_waitcnt vmcnt(0)
            0xBF81_0000,
        ];
        let native = NativeProgram {
            stage: HwStage::Cs,
            wave64: false,
            vgprs: 4,
            layout: vec![crate::native::RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 0,
                slot: 0,
            }],
            used: vec![crate::native::UsedResource {
                kind: crate::native::ResourceType::Srv,
                root: RootType::Table,
                table_offset_dwords: 0,
                lower_bound: 0,
                stride: 0,
                dwords: 8,
                user_data: 0,
                slot: 0,
            }],
            io: StageIo::Cs(ComputeIo {
                rsrc2: 1 << 1,
                threads: [32, 1, 1],
            }),
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let bytes = crate::dxbc::build(&[]);
        let c = Container::parse(&bytes).unwrap();
        let p = ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
        let st = structure::structure(&p).unwrap();
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let io = io::raise(&p, &native).unwrap();
        let out = emit(&c, &native, &p, &st, &io, &res).unwrap();
        let host = Container::parse(&out.dxil).unwrap();
        // Runtime info version 3, which names the entry.
        assert_eq!(
            host.part(FourCC::PSV0).unwrap().data[..4],
            52u32.to_le_bytes()
        );
        #[cfg(windows)]
        if let Ok(mut v) = super::validator::Validator::load(
            super::validator::Validator::default_path().as_deref(),
        ) {
            v.validate(&mut out.dxil.clone()).unwrap();
        }
    }

    #[test]
    fn immediate_sampler_slots_distinguish_comparison_uses() {
        let words = [
            0xBE81_0380u32, // s_mov_b32 s1, 0
            0xF40C_0000,
            0xFA00_0000, // s_load_dwordx8 s[0:7], s[0:1], null
            0xBE88_0380, // s_mov_b32 s8, 0
            0xBE89_0380, // s_mov_b32 s9, 0
            0xBE8A_0380, // s_mov_b32 s10, 0
            0xBE8B_0380, // s_mov_b32 s11, 0
            0x7E00_02F0, // v_mov_b32 v0, 0.5 (comparison reference)
            0x7E02_02F0, // v_mov_b32 v1, 0.5 (u)
            0x7E04_02F0, // v_mov_b32 v2, 0.5 (v)
            0xBF8C_0070, // s_waitcnt vmcnt(0) lgkmcnt(0)
            0xF080_0108,
            0x0040_0301, // image_sample v3, v[1:2], s[0:7], s[8:11]
            0xF0A0_0108,
            0x0040_0400, // image_sample_c v4, v[0:2], s[0:7], s[8:11]
            0xF0BC_0108,
            0x0040_0500, // image_sample_c_lz v5, v[0:2], s[0:7], s[8:11]
            0xF080_0108,
            0x0040_0601, // image_sample v6, v[1:2], s[0:7], s[8:11]
            0xBF8C_3F70, // s_waitcnt vmcnt(0)
            0xF800_180F,
            0x0605_0403, // exp mrt0, v3, v4, v5, v6 done vm
            0xBF81_0000,
        ];
        let native = NativeProgram {
            stage: HwStage::Ps,
            wave64: false,
            vgprs: 7,
            layout: vec![crate::native::RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 0,
                slot: 0,
            }],
            used: vec![crate::native::UsedResource {
                kind: crate::native::ResourceType::Srv,
                root: RootType::Table,
                table_offset_dwords: 0,
                lower_bound: 0,
                stride: 0,
                dwords: 8,
                user_data: 0,
                slot: 0,
            }],
            io: StageIo::Ps {
                inputs: vec![],
                input_addr: 0,
                db_shader_control: 0,
                patches: vec![],
            },
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let output = SigElement {
            name: "SV_Target".into(),
            index: 0,
            kind: 16,
            comp: 9,
            interp: 0,
            row: Some(0),
            col: 0,
            cols: 4,
            usage: 15,
            half: false,
        };
        let osg1 = container::signature(&[output], false);
        let bytes = crate::dxbc::build(&[(FourCC::OSG1, &osg1)]);
        let c = Container::parse(&bytes).unwrap();
        let p = ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
        let st = structure::structure(&p).unwrap();
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let io = io::raise(&p, &native).unwrap();
        let out = emit(&c, &native, &p, &st, &io, &res).unwrap();

        let sampler = StaticSampler::from_words([0; 4]);
        let comparison = StaticSampler {
            filter: sampler.filter | 0x80,
            ..sampler
        };
        assert_eq!(out.samplers, [[0; 4]; 2]);
        assert_eq!(out.static_samplers, [sampler, comparison]);
        #[cfg(windows)]
        if let Some(path) = super::validator::Validator::default_path() {
            let mut v = super::validator::Validator::load(Some(&path)).unwrap();
            v.validate(&mut out.dxil.clone()).unwrap();
        }
    }

    /// A wave64 compute program that writes only EXEC's high dword
    /// (`s_mov_b32 exec_hi, 0`) before a vector instruction. The new mask is
    /// opaque and keyed by the unchanged low dword, so building its lane bit
    /// would need the mask's own value, and recursing on it overflows the
    /// stack, which takes the whole process down (a case random-input
    /// testing found). So the instruction fails like any other that
    /// cannot be expressed: its result is missing, and only a side effect
    /// that uses it stops the translation.
    #[test]
    fn an_exec_high_write_does_not_overflow_the_stack() {
        // s_mov_b32 exec_hi, 0; v_mov_b32 v1, v0; s_endpgm
        let words = [0xBEFF_0380u32, 0x7E02_0300, 0xBF81_0000];
        let native = NativeProgram {
            stage: HwStage::Cs,
            wave64: true,
            vgprs: 2,
            layout: vec![],
            used: vec![],
            io: StageIo::Cs(ComputeIo {
                rsrc2: 0,
                threads: [64, 1, 1],
            }),
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let p = ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
        let st = structure::structure(&p).unwrap();
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let io = io::raise(&p, &native).unwrap();
        let container = crate::dxbc::build(&[]);
        let c = Container::parse(&container).unwrap();
        if let Err(e) = emit(&c, &native, &p, &st, &io, &res) {
            assert!(e.to_string().contains("its own value"), "{e}");
        }
    }

    /// A pixel shader writing a constant colour.
    #[cfg(windows)]
    fn constant_color() -> Vec<u8> {
        let mut s = Shader::new(true);
        s.outputs.push(SigElement {
            name: "SV_Target".into(),
            index: 0,
            kind: 16,
            comp: 9,
            interp: 0,
            row: Some(0),
            col: 0,
            cols: 4,
            usage: 15,
            half: false,
        });
        let b = s.entry;
        for (c, v) in [1.0f32, 0.5, 0.25, 1.0].into_iter().enumerate() {
            let args = [
                s.m.i32(0),
                s.m.i32(0),
                s.m.i8(c as u8),
                s.m.f32(v.to_bits()),
            ];
            s.op(b, "storeOutput.f32", Attr::NoUnwind, s.t.void, 5, &args);
        }
        s.m.terminate(b, super::bitcode::Term::Ret);
        s.finish()
    }

    #[test]
    #[cfg(windows)]
    fn stub_pipeline_is_created() {
        let host = match super::host::Host::new(false) {
            Ok(host) => host,
            Err(e) => {
                eprintln!("no SM 6.6 device ({e}); skipped");
                return;
            }
        };
        let ps = super::HostShader {
            stage: crate::HwStage::Ps,
            dxil: constant_color(),
            user_data: Vec::new(),
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: Vec::new(),
            root_srvs: Vec::new(),
            root_uavs: Vec::new(),
            memory: false,
            memory_writes: false,
            view_addresses: false,
            heap: false,
            heap_writes: false,
            view_marks: false,
            wave64_why: None,
            thread_totals: None,
        };
        let file = |var: &str, stage| {
            std::env::var(var).ok().map(|p| super::HostShader {
                stage,
                dxil: std::fs::read(p).unwrap(),
                user_data: Vec::new(),
                samplers: Vec::new(),
                static_samplers: Vec::new(),
                root_cbvs: Vec::new(),
                root_srvs: Vec::new(),
                root_uavs: Vec::new(),
                memory: false,
                memory_writes: false,
                view_addresses: false,
                heap: false,
                heap_writes: false,
                view_marks: false,
                wave64_why: None,
                thread_totals: None,
            })
        };
        let ps = file("VICTORY_REF_PS", crate::HwStage::Ps).unwrap_or(ps);
        let vs = file("VICTORY_REF_VS", crate::HwStage::Vs)
            .unwrap_or_else(|| super::host::stub_vs(&ps).unwrap());
        if let Ok(mut v) = super::validator::Validator::load(
            super::validator::Validator::default_path().as_deref(),
        ) {
            v.validate(&mut vs.dxil.clone()).unwrap();
        }
        host.pipeline(&vs, &ps).unwrap();
        // The runtime checks the container hash: no hash or a wrong one is
        // refused. (Recent runtimes also take sixteen 0x01 bytes, a bypass
        // value; ours works with older ones too.)
        let mut wrong = ps.dxil[4..20].to_vec();
        wrong[0] ^= 1;
        for digest in [&[0u8; 16][..], &wrong] {
            let mut other = ps.clone();
            other.dxil[4..20].copy_from_slice(digest);
            assert!(
                host.pipeline(&vs, &other).is_err(),
                "digest {digest:02x?} accepted"
            );
        }
    }

    #[test]
    #[cfg(windows)]
    fn constant_color_validates() {
        let mut c = constant_color();
        let path = super::validator::Validator::default_path();
        let Ok(mut v) = super::validator::Validator::load(path.as_deref()) else {
            eprintln!("no dxil.dll; skipped");
            return;
        };
        let ours = c[4..20].to_vec();
        v.validate(&mut c).unwrap();
        assert_eq!(c[4..20], ours[..], "our hash differs from the validator's");
    }

    /// Triangle (0, 1, 2), each corner's 9-bit index in its 10-bit field.
    const TRIANGLE: u32 = 1 << 10 | 2 << 20;
    /// The edge flags of the three corners (bits 9, 19 and 29).
    const EDGE_FLAGS: u32 = 1 << 9 | 1 << 19 | 1 << 29;
    /// The culling bit.
    const CULL: u32 = 1 << 31;

    /// A one-wave (32-lane) triangle mesh program whose lanes all export
    /// primitive `prim` and, as vertex `lane`, the position
    /// (lane & 1 ? 3 : -1, lane & 2 ? 3 : -1, 0.5, 1): triangle (0, 1, 2)
    /// covers the whole target.
    fn triangle_mesh(prim: u32) -> Result<HostShader, ShaderError> {
        triangle_mesh_with(prim, false, false, 1, Options::default()).map(|m| m.1)
    }

    /// [`triangle_mesh`] of one wave of 32 or 64 lanes, made as `options`
    /// say, with the console container it came from; `slots_per_lane`
    /// primitive slots per lane (the lanes export the first only).
    fn triangle_mesh_with(
        prim: u32,
        wave64: bool,
        group_z: bool,
        slots_per_lane: u32,
        options: Options,
    ) -> Result<(Vec<u8>, HostShader), ShaderError> {
        let lanes = if wave64 { 64 } else { 32 };
        triangle_mesh_sized(prim, wave64, group_z, slots_per_lane, (0, lanes), options)
    }

    /// [`triangle_mesh_with`] declaring `rows.0` more four-component
    /// outputs after the position (which no lane writes) and `rows.1`
    /// vertices.
    fn triangle_mesh_sized(
        prim: u32,
        wave64: bool,
        group_z: bool,
        slots_per_lane: u32,
        rows: (u32, u32),
        options: Options,
    ) -> Result<(Vec<u8>, HostShader), ShaderError> {
        let lanes = if wave64 { 64 } else { 32 };
        // The position's z is the group number (as the console passes it in
        // v5, times the group's lanes) instead of 0.5 when `group_z`.
        let mut words: Vec<u32> = if group_z {
            vec![
                0x7E00_0505, // v_readfirstlane_b32 s0, v5
                0x7E0C_0C00, // v_cvt_f32_u32 v6, s0
            ]
        } else {
            vec![0x7E0C_02F0] // v_mov_b32 v6, 0.5
        };
        words.extend([
            0xD765_0001u32, // v_mbcnt_lo_u32_b32 v1, -1, 0
            0x0001_00C1,
            0x3604_0281, // v_and_b32 v2, 1, v1
            0x3606_0282, // v_and_b32 v3, 2, v1
            0x7E04_0D02, // v_cvt_f32_u32 v2, v2
            0x7E06_0D03, // v_cvt_f32_u32 v3, v3
            0x1008_04F6, // v_mul_f32 v4, 4.0, v2
            0x0608_08F3, // v_add_f32 v4, -1.0, v4
            0x100A_06F4, // v_mul_f32 v5, 2.0, v3
            0x060A_0AF3, // v_add_f32 v5, -1.0, v5
            0x7E0E_02F2, // v_mov_b32 v7, 1.0
            0x7E12_02FF, // v_mov_b32 v9, prim
            prim,
            0xF800_0941, // exp prim v9, off, off, off done
            0x0000_0009,
            0xF800_08CF, // exp pos0 v4, v5, v6, v7 done
            0x0706_0504,
            0xBF81_0000, // s_endpgm
        ]);
        let native = NativeProgram {
            stage: HwStage::Ms,
            wave64,
            vgprs: 10,
            layout: vec![],
            used: vec![],
            io: StageIo::Ms(crate::native::MeshIo {
                outputs: vec![],
                clip_cntl: 0,
                threads: lanes,
                max_vertices: rows.1,
                max_primitives: lanes * slots_per_lane,
                topology: 2,
                lds_bytes: 0,
            }),
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let position = SigElement {
            name: "SV_Position".into(),
            index: 0,
            kind: 3,
            comp: 9,
            interp: 0,
            row: Some(0),
            col: 0,
            cols: 4,
            usage: 0xF,
            half: false,
        };
        let more = (1..=rows.0).map(|row| SigElement {
            name: "TEXCOORD".into(),
            index: row - 1,
            kind: 0,
            row: Some(row),
            ..position.clone()
        });
        let elements: Vec<SigElement> = std::iter::once(position.clone()).chain(more).collect();
        let osg1 = container::signature(&elements, false);
        let bytes = crate::dxbc::build(&[(FourCC::OSG1, &osg1)]);
        let c = Container::parse(&bytes)?;
        let p = ir::build(&native.patched_code(), native.wave64, native.vgprs)?;
        let st = structure::structure(&p)?;
        let res = resource::track(&p, &native.layout, native.stage, Some(&st))?;
        let io = io::raise(&p, &native)?;
        let shader = emit_with(&c, &native, &p, &st, &io, &res, options)?;
        Ok((bytes, shader))
    }

    /// A mesh program made as compute (no mesh shaders needed) writes the
    /// vertices and triangles the mesh shader outputs, group by group from
    /// the dispatch's first, and the vertex shader made for it draws them
    /// as `mesh_triangles_draw` draws the mesh shader. Waves of 32 and 64,
    /// three groups, a culled primitive (the prologue's degenerate one
    /// stays).
    #[test]
    fn mesh_as_compute_draws_as_a_mesh_shader() {
        use super::host::{Dispatch, Draw, Host, Root};
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_SHADER_VISIBILITY_ALL, D3D12_SHADER_VISIBILITY_VERTEX,
        };
        let _one = super::valu_tests::ONE_AT_A_TIME
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let options = Options {
            mesh_as_compute: true,
            ..Options::default()
        };
        let ps = constant_color();
        let mut ran = 0;
        for (label, warp) in [("hardware", false), ("warp", true)] {
            let Ok(host) = Host::new(warp) else {
                eprintln!("no SM 6.6 {label} device; skipped");
                continue;
            };
            for wave64 in [false, true] {
                let lanes = if wave64 { 64u32 } else { 32 };
                // Last: twice as many primitive slots as lanes, the ones no
                // lane exports culled.
                for (prim, culled, per_lane) in [
                    (TRIANGLE, false, 1),
                    (TRIANGLE | EDGE_FLAGS | CULL, true, 1),
                    (TRIANGLE, false, 2),
                    // Nine slots a lane: 288 or 576 primitives, past the
                    // 256 a host's mesh stage takes.
                    (TRIANGLE, false, 9),
                ] {
                    let what = format!("{label}, wave64 {wave64}, {prim:#x}, {per_lane} slots a lane");
                    let prims = lanes * per_lane;
                    // The group number arrives times the group's lanes (no
                    // PSV0 here: the translator's fallback).
                    let stride = lanes;
                    let (console, cs) = triangle_mesh_with(prim, wave64, false, per_lane, options)
                        .unwrap_or_else(|e| panic!("{what}: {e}"));
                    // The same with the group number as z, for the readback.
                    let (_, cs_z) = triangle_mesh_with(prim, wave64, true, per_lane, options)
                        .unwrap_or_else(|e| panic!("{what}: group z: {e}"));
                    let vs = mesh_vertex_shader(&console).unwrap();
                    assert_eq!(vs.stride, MESH_ELEMENT_BYTES, "{what}");
                    let path = super::validator::Validator::default_path();
                    if let Ok(mut v) = super::validator::Validator::load(path.as_deref()) {
                        for d in [&cs.dxil, &cs_z.dxil, &vs.shader.dxil] {
                            v.validate(&mut d.clone()).unwrap_or_else(|e| panic!("{what}: {e}"));
                        }
                    }
                    // A compute shader: program kind 5 in the DXIL part.
                    let c = Container::parse(&cs.dxil).unwrap();
                    let dxil = c.part(FourCC::DXIL).unwrap().data;
                    assert_eq!(crate::dxbc::u32_at(dxil, 0).unwrap() >> 16, 5, "{what}");
                    // Any host wave size (module notes): none is asked for.
                    assert_eq!(required_waves(&cs.dxil), None, "{what}");
                    let root = host
                        .root_signature_with(
                            &[(&cs_z, D3D12_SHADER_VISIBILITY_ALL)],
                            &[(0, MESH_SPACE, 2), (1, MESH_SPACE, 2), (1, MESH_SPACE, 1)],
                        )
                        .unwrap();
                    let pso = host
                        .compute_pipeline_with(&root, &cs_z.dxil)
                        .unwrap_or_else(|e| panic!("{what}: compute pipeline: {e}"));
                    // The dispatch runs the title's groups 5 to 7.
                    let (groups, base) = (3, 5);
                    let out = host
                        .dispatch(
                            &root,
                            &pso,
                            &Dispatch {
                                roots: vec![
                                    (0, Root::Constants(vec![0])),
                                    (1, Root::Uav(groups * lanes * 4)),
                                    (2, Root::Uav(groups * prims * 3)),
                                    (3, Root::View { srv: true, data: vec![base] }),
                                ],
                                views: &[],
                                samplers: &[],
                                groups: [groups, 1, 1],
                            },
                        )
                        .unwrap_or_else(|e| panic!("{what}: dispatch: {e}"));
                    let [vertices, triangles] = &out[..] else {
                        panic!("{what}: {} buffers read back", out.len());
                    };
                    for v in 0..groups * lanes {
                        // `v_mbcnt_lo`: lanes past 32 count the 32 below.
                        let lane = (v % lanes).min(32);
                        let want = [
                            4.0 * (lane & 1) as f32 - 1.0,
                            2.0 * (lane & 2) as f32 - 1.0,
                            ((base + v / lanes) * stride) as f32,
                            1.0,
                        ];
                        let at = v as usize * 4;
                        let got: Vec<f32> = vertices[at..at + 4].iter().map(|&b| f32::from_bits(b)).collect();
                        assert_eq!(got, want, "{what}: vertex {v}");
                    }
                    for t in 0..groups * prims {
                        let first = t / prims * lanes;
                        let exported = t % prims < lanes && !culled;
                        let want = if exported { [first, first + 1, first + 2] } else { [first; 3] };
                        let at = t as usize * 3;
                        assert_eq!(triangles[at..at + 3], want, "{what}: triangle {t}");
                    }
                    if culled {
                        continue;
                    }
                    // The first triangle's corners, drawn by the vertex shader
                    // from what the program without group z writes.
                    let vertices: Vec<u32> = (0..3u32)
                        .flat_map(|l| [4.0 * (l & 1) as f32 - 1.0, 2.0 * (l & 2) as f32 - 1.0, 0.5, 1.0])
                        .map(f32::to_bits)
                        .collect();
                    let root = host
                        .root_signature_with(
                            &[(&cs, D3D12_SHADER_VISIBILITY_ALL)],
                            &[(0, MESH_SPACE, 2), (1, MESH_SPACE, 2), (1, MESH_SPACE, 1)],
                        )
                        .unwrap();
                    let pso = host.compute_pipeline_with(&root, &cs.dxil).unwrap();
                    let out = host
                        .dispatch(
                            &root,
                            &pso,
                            &Dispatch {
                                roots: vec![
                                    (0, Root::Constants(vec![0])),
                                    (1, Root::Uav(lanes * 4)),
                                    (2, Root::Uav(prims * 3)),
                                    (3, Root::View { srv: true, data: vec![0] }),
                                ],
                                views: &[],
                                samplers: &[],
                                groups: [1, 1, 1],
                            },
                        )
                        .unwrap_or_else(|e| panic!("{what}: dispatch: {e}"));
                    assert_eq!(out[0][..12], vertices[..], "{what}: first triangle");
                    let vroot = host
                        .root_signature_with(&[(&vs.shader, D3D12_SHADER_VISIBILITY_VERTEX)], &[(0, MESH_SPACE, 1)])
                        .unwrap();
                    let vpso = host
                        .pipeline_with(&vroot, &vs.shader.dxil, &ps)
                        .unwrap_or_else(|e| panic!("{what}: vertex pipeline: {e}"));
                    let texels = host
                        .draw(
                            &vroot,
                            &vpso,
                            &Draw {
                                roots: vec![
                                    (0, Root::Constants(vec![0])),
                                    (1, Root::View { srv: true, data: out[0].clone() }),
                                ],
                                textures: &[],
                                samplers: &[],
                                vertices: &[],
                                stride: 0,
                                size: (16, 16),
                                mesh_groups: 0,
                            },
                        )
                        .unwrap_or_else(|e| panic!("{what}: draw: {e}"));
                    assert!(
                        texels.iter().all(|t| *t == [1.0, 0.5, 0.25, 1.0]),
                        "{what}: {} of 256 texels lit",
                        texels.iter().filter(|t| t[3] != 0.0).count()
                    );
                }
            }
            eprintln!("{label}: mesh program made as compute drew");
            ran += 1;
        }
        if ran == 0 {
            eprintln!("no SM 6.6 device; skipped");
        }
    }

    /// A mesh program past what a host's mesh stage takes — nine primitive
    /// slots a lane, 288 or 576 — is made as compute whatever the options
    /// say: no host runs it as a mesh shader, and a host without mesh
    /// shaders gets the same program. Within the limits the options decide.
    #[test]
    fn mesh_past_the_hosts_size_limit_is_made_as_compute() {
        for wave64 in [false, true] {
            let what = format!("wave64 {wave64}");
            let compute = triangle_mesh_with(
                TRIANGLE,
                wave64,
                false,
                9,
                Options {
                    mesh_as_compute: true,
                    ..Options::default()
                },
            )
            .unwrap_or_else(|e| panic!("{what}: {e}"));
            let either =
                triangle_mesh_with(TRIANGLE, wave64, false, 9, Options::default())
                    .unwrap_or_else(|e| panic!("{what}: {e}"));
            assert_eq!(either.1.stage, HwStage::Cs, "{what}");
            assert_eq!(either.1, compute.1, "{what}");
            let within =
                triangle_mesh_with(TRIANGLE, wave64, false, 1, Options::default())
                    .unwrap_or_else(|e| panic!("{what}: {e}"));
            assert_eq!(within.1.stage, HwStage::Ms, "{what}");
        }
    }

    /// A mesh program whose outputs pass what a host's mesh stage takes
    /// (vertex elements' components times the vertex maximum, four bytes
    /// each, past 32768) is made as compute whatever the options say;
    /// one at the budget stays a mesh shader. Seventeen four-component
    /// rows of 128 vertices are 34816 bytes, sixteen exactly 32768. Both
    /// forms pass dxil.dll, where there is one (the mesh form past the
    /// budget is what it refused: "vertex plus primitive output size").
    #[test]
    fn mesh_past_the_hosts_output_budget_is_made_as_compute() {
        #[cfg(windows)]
        let mut validator = super::validator::Validator::load(
            super::validator::Validator::default_path().as_deref(),
        )
        .ok();
        for wave64 in [false, true] {
            for (extra, stage) in [(15, HwStage::Ms), (16, HwStage::Cs)] {
                let what = format!("wave64 {wave64}, {} rows", extra + 1);
                let made = |options| {
                    triangle_mesh_sized(TRIANGLE, wave64, false, 1, (extra, 128), options)
                        .unwrap_or_else(|e| panic!("{what}: {e}"))
                        .1
                };
                let shader = made(Options::default());
                assert_eq!(shader.stage, stage, "{what}");
                if stage == HwStage::Cs {
                    let compute = made(Options {
                        mesh_as_compute: true,
                        ..Options::default()
                    });
                    assert_eq!(shader, compute, "{what}");
                }
                #[cfg(windows)]
                if let Some(v) = validator.as_mut() {
                    v.validate(&mut shader.dxil.clone())
                        .unwrap_or_else(|e| panic!("{what}: {e}"));
                }
            }
        }
    }

    /// A primitive export's corners are 9-bit indices: the edge flag above
    /// each (bits 9, 19, 29) is no part of it. Masking ten bits made a
    /// flagged corner index 512 or more, past any mesh program's vertices
    /// (the draw test below shows the triangle). Flagged, unflagged and
    /// culled exports translate, and dxil.dll, where there is one, takes
    /// each module.
    #[test]
    fn primitive_export_indices_drop_the_edge_flags() {
        #[cfg(windows)]
        let mut validator = super::validator::Validator::load(
            super::validator::Validator::default_path().as_deref(),
        )
        .ok();
        for prim in [
            TRIANGLE,
            TRIANGLE | EDGE_FLAGS,
            TRIANGLE | EDGE_FLAGS | CULL,
        ] {
            let ms = triangle_mesh(prim).unwrap_or_else(|e| panic!("{prim:#x}: {e}"));
            #[cfg(windows)]
            if let Some(v) = validator.as_mut() {
                v.validate(&mut ms.dxil.clone())
                    .unwrap_or_else(|e| panic!("{prim:#x}: {e}"));
            }
        }
    }

    /// A triangle mesh program on the host GPU and on WARP (where they have
    /// mesh shaders): triangle (0, 1, 2) covers the target with its corners'
    /// edge flags set as without them; with the culling bit, nothing is lit.
    #[test]
    #[cfg(windows)]
    fn edge_flagged_triangles_draw_as_unflagged_ones() {
        use super::host::{Draw, Host, Root};
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_FEATURE_D3D12_OPTIONS7, D3D12_FEATURE_DATA_D3D12_OPTIONS7,
            D3D12_MESH_SHADER_TIER_NOT_SUPPORTED, D3D12_SHADER_VISIBILITY_MESH,
        };
        let _one = super::valu_tests::ONE_AT_A_TIME
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let ps = constant_color();
        let mut ran = 0;
        for (label, warp) in [("hardware", false), ("warp", true)] {
            let Ok(host) = Host::new(warp) else {
                eprintln!("no SM 6.6 {label} device; skipped");
                continue;
            };
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS7::default();
            // test-host-query: a test asking whether it can run here.
            // SAFETY: the query writes the structure of the given size.
            let queried = unsafe {
                host.device.CheckFeatureSupport(
                    D3D12_FEATURE_D3D12_OPTIONS7,
                    (&raw mut options).cast(),
                    size_of_val(&options) as u32,
                )
            };
            if queried.is_err() || options.MeshShaderTier == D3D12_MESH_SHADER_TIER_NOT_SUPPORTED {
                eprintln!("no mesh shaders on the {label} device; skipped");
                continue;
            }
            for (prim, culled) in [
                (TRIANGLE, false),
                (TRIANGLE | EDGE_FLAGS, false),
                (TRIANGLE | EDGE_FLAGS | CULL, true),
            ] {
                let ms = triangle_mesh(prim).unwrap();
                let root = host
                    .root_signature_for(&[(&ms, D3D12_SHADER_VISIBILITY_MESH)])
                    .unwrap();
                let pso = host
                    .mesh_pipeline_with(&root, &ms.dxil, &ps)
                    .unwrap_or_else(|e| panic!("{label}: mesh pipeline: {e}"));
                let texels = host
                    .draw(
                        &root,
                        &pso,
                        &Draw {
                            roots: vec![(0, Root::Constants(vec![0]))],
                            textures: &[],
                            samplers: &[],
                            vertices: &[],
                            stride: 0,
                            size: (16, 16),
                            mesh_groups: 1,
                        },
                    )
                    .unwrap_or_else(|e| panic!("{label}: draw: {e}"));
                let lit = texels.iter().filter(|t| t[3] != 0.0).count();
                if culled {
                    assert_eq!(lit, 0, "{label}, {prim:#x}: a culled triangle lit texels");
                    continue;
                }
                assert!(
                    texels.iter().all(|t| *t == [1.0, 0.5, 0.25, 1.0]),
                    "{label}, {prim:#x}: {lit} of 256 texels lit"
                );
            }
            eprintln!("{label}: edge-flagged triangles drew");
            ran += 1;
        }
        if ran == 0 {
            eprintln!("no device with mesh shaders; skipped");
        }
    }

    /// A pixel shader interpolating at sample positions (PERSP_SAMPLE
    /// barycentrics, `SPI_PS_INPUT_ADDR` bit 0) runs at sample frequency:
    /// DXC's PSV0 says so in PSInfo.SampleFrequency (runtime info byte 1)
    /// whenever an input is interpolated per sample.
    #[test]
    fn sample_interpolated_inputs_set_psv_sample_frequency() {
        let words = [
            0xC808_0000u32, // v_interp_p1_f32 v2, v0, attr0.x
            0xC809_0001,    // v_interp_p2_f32 v2, v1, attr0.x
            0xF800_180F,
            0x0202_0202, // exp mrt0, v2, v2, v2, v2 done vm
            0xBF81_0000,
        ];
        let psv_of = |input_addr: u32| {
            let native = super::NativeProgram {
                stage: super::HwStage::Ps,
                wave64: false,
                vgprs: 4,
                layout: vec![],
                used: vec![],
                io: crate::native::StageIo::Ps {
                    inputs: vec![crate::native::PsInput {
                        usage: crate::native::Usage::Generic,
                        row: 0,
                        mask: 0b1111,
                        attr: 0,
                        flat: false,
                        fp16: false,
                        pack2: false,
                        row2: 0,
                    }],
                    input_addr,
                    db_shader_control: 0,
                    patches: vec![],
                },
                code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
            };
            let el = |name: &str, kind, usage| SigElement {
                name: name.into(),
                index: 0,
                kind,
                comp: 9,
                interp: 0,
                row: Some(0),
                col: 0,
                cols: 4,
                usage,
                half: false,
            };
            let isg1 = super::container::signature(&[el("TEXCOORD", 0, 0)], true);
            let osg1 = super::container::signature(&[el("SV_Target", 16, 15)], false);
            let bytes =
                crate::dxbc::build(&[(super::FourCC::ISG1, &isg1), (super::FourCC::OSG1, &osg1)]);
            let c = super::Container::parse(&bytes).unwrap();
            let p = crate::ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
            let st = crate::structure::structure(&p).unwrap();
            let res = crate::resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
            let io = crate::io::raise(&p, &native).unwrap();
            let out = super::emit(&c, &native, &p, &st, &io, &res).unwrap();
            // dxil.dll, where there is one, checks PSV0 against the module.
            #[cfg(windows)]
            if let Ok(mut v) = super::validator::Validator::load(
                super::validator::Validator::default_path().as_deref(),
            ) {
                v.validate(&mut out.dxil.clone()).unwrap();
            }
            let host = super::Container::parse(&out.dxil).unwrap();
            host.part(super::FourCC::PSV0).unwrap().data.to_vec()
        };
        // Runtime info starts after its size; PSInfo is {DepthOutput, SampleFrequency}.
        let center = psv_of(1 << 1);
        assert_eq!(center[4 + 1], 0, "center interpolation is per pixel");
        let sample = psv_of(1 << 0);
        assert_eq!(sample[4 + 1], 1, "PSInfo.SampleFrequency");
    }

    /// Emits a pixel program of `words` with these inputs and signatures.
    fn emit_pixel(
        words: &[u32],
        inputs: Vec<crate::native::PsInput>,
        input_addr: u32,
        isg1: &[u8],
        osg1: &[u8],
    ) -> Result<HostShader, ShaderError> {
        emit_pixel_with(words, inputs, input_addr, isg1, osg1, Options::default())
    }

    fn emit_pixel_with(
        words: &[u32],
        inputs: Vec<crate::native::PsInput>,
        input_addr: u32,
        isg1: &[u8],
        osg1: &[u8],
        options: Options,
    ) -> Result<HostShader, ShaderError> {
        let native = super::NativeProgram {
            stage: super::HwStage::Ps,
            wave64: false,
            vgprs: 8,
            layout: vec![],
            used: vec![],
            io: crate::native::StageIo::Ps {
                inputs,
                input_addr,
                db_shader_control: 0,
                patches: vec![],
            },
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let bytes = crate::dxbc::build(&[(FourCC::ISG1, isg1), (FourCC::OSG1, osg1)]);
        let c = Container::parse(&bytes).unwrap();
        let p = ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
        let st = structure::structure(&p).unwrap();
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let io = io::raise(&p, &native)?;
        let out = emit_with(&c, &native, &p, &st, &io, &res, options)?;
        // dxil.dll, where there is one, checks the module.
        #[cfg(windows)]
        if let Ok(mut v) = super::validator::Validator::load(
            super::validator::Validator::default_path().as_deref(),
        ) {
            v.validate(&mut out.dxil.clone()).unwrap();
        }
        Ok(out)
    }

    /// A float4 element per row (16-bit ones declared so in the part).
    fn rows(elements: &[(&str, u8, bool)], input: bool) -> Vec<u8> {
        let els: Vec<SigElement> = elements
            .iter()
            .enumerate()
            .map(|(row, &(name, kind, _))| SigElement {
                name: name.into(),
                index: if kind == 3 { 0 } else { row as u32 },
                kind,
                comp: 9,
                interp: 0,
                row: Some(row as u32),
                col: 0,
                cols: 4,
                usage: 0,
                half: false,
            })
            .collect();
        let mut part = container::signature(&els, input);
        for (row, &(.., half)) in elements.iter().enumerate() {
            if half {
                part[8 + 32 * row + 16] = 6;
            }
        }
        part
    }

    /// Attribute 0 in row 0, 16-bit (one value per dword) or not.
    fn texcoord(fp16: bool) -> crate::native::PsInput {
        crate::native::PsInput {
            usage: crate::native::Usage::Generic,
            row: 0,
            mask: 1,
            attr: 0,
            flat: false,
            fp16,
            pack2: false,
            row2: 0,
        }
    }

    /// A 16-bit result written over a first interpolation half keeps that
    /// half's high 16 bits, which have no host form: what reads only the low
    /// half translates, a read of the whole dword does not.
    #[test]
    fn a_half_over_a_first_interpolation_half_reads_as_a_half() {
        let program = |read: u32| {
            let words = [
                0xD742_0002u32,
                0x0002_0000, // v_interp_p1ll_f16 v2, v0, attr0.x
                0xD75A_0003,
                0x040A_0200, // v_interp_p2_f16 v3, v1, attr0.x, v2
                0xCC21_0002,
                0x0A01_E503, // v_fma_mixlo_f16 v2, sel_lo(v3), 1.0, 0
                read,        // v4 from v2
                0xF800_180F,
                0x0404_0404, // exp mrt0, v4, v4, v4, v4 done vm
                0xBF81_0000,
            ];
            let isg1 = rows(&[("TEXCOORD", 0, true)], true);
            let osg1 = rows(&[("SV_Target", 16, false)], false);
            emit_pixel(&words, vec![texcoord(true)], 1 << 1, &isg1, &osg1)
        };
        program(0x7E08_1702).unwrap(); // v_cvt_f32_f16 v4, v2
        program(0x3408_0490).unwrap(); // v_lshlrev_b32 v4, 16, v2
        let whole = program(0x7E08_0302).unwrap_err(); // v_mov_b32 v4, v2
        assert!(whole.to_string().contains("first half"), "{whole}");
        let part = program(0x3408_0488).unwrap_err(); // v_lshlrev_b32 v4, 8, v2
        assert!(part.to_string().contains("first half"), "{part}");
    }

    /// A barycentric register read as a number comes from the host's
    /// `SV_Barycentrics`; a program that only interpolates with them asks
    /// the host for none.
    #[test]
    fn barycentrics_read_directly_come_from_the_host() {
        let program = |read: u32| {
            let words = [
                0xC808_0000u32, // v_interp_p1_f32 v2, v0, attr0.x
                0xC809_0001,    // v_interp_p2_f32 v2, v1, attr0.x
                read,           // v3 from j or from the attribute
                0xF800_180F,
                0x0303_0302, // exp mrt0, v2, v3, v3, v3 done vm
                0xBF81_0000,
            ];
            let isg1 = rows(&[("TEXCOORD", 0, false)], true);
            let osg1 = rows(&[("SV_Target", 16, false)], false);
            emit_pixel(&words, vec![texcoord(false)], 1 << 1, &isg1, &osg1).unwrap()
        };
        let direct = program(0x7E06_0301); // v_mov_b32 v3, v1
        assert!(super::uses_barycentrics(&direct.dxil));
        let plain = program(0x7E06_0302); // v_mov_b32 v3, v2
        assert!(!super::uses_barycentrics(&plain.dxil));
    }

    /// On a host without `SV_Barycentrics` ([`Options::no_barycentrics`]) a
    /// program that reads i or j as a number is refused rather than given a
    /// host value it has no source for; one that only interpolates, or
    /// overwrites them before reading, is made as before and asks for none.
    #[test]
    fn no_host_barycentrics_refuse_a_number_read_only() {
        let lacking = Options { no_barycentrics: true, ..Options::default() };
        let program = |read: u32| {
            let words = [
                0xC808_0000u32, // v_interp_p1_f32 v2, v0, attr0.x
                0xC809_0001,    // v_interp_p2_f32 v2, v1, attr0.x
                read,
                0xF800_180F,
                0x0303_0302, // exp mrt0, v2, v3, v3, v3 done vm
                0xBF81_0000,
            ];
            let isg1 = rows(&[("TEXCOORD", 0, false)], true);
            let osg1 = rows(&[("SV_Target", 16, false)], false);
            emit_pixel_with(&words, vec![texcoord(false)], 1 << 1, &isg1, &osg1, lacking)
        };
        let direct = program(0x7E06_0301); // v_mov_b32 v3, v1
        assert!(direct.unwrap_err().to_string().contains("barycentrics read directly"));
        let plain = program(0x7E06_0302).unwrap(); // v_mov_b32 v3, v2
        assert!(!super::uses_barycentrics(&plain.dxil));
    }

    /// Without `SV_Barycentrics`, a join of j with another value (the lanes
    /// of one path rewrote it, the others keep j) is read after a branch on a
    /// condition c, inside it, past a write of j under c (EXEC narrowed
    /// again by the same compare, no branch). Every lane that reaches the
    /// read met c, so each rewrote j first: the program is made. It stays
    /// refused where nothing rewrites j (a real read of j) and where the
    /// rewrite uses the old j (`v_fmac_f32`; the IR lists the destination
    /// read of every vector write alike).
    #[test]
    fn no_host_barycentrics_join_is_pruned_by_the_condition_every_rewriting_lane_met() {
        let lacking = Options { no_barycentrics: true, ..Options::default() };
        let program = |inner: u32, rewrite: u32| {
            let words = [
                0xC810_0000u32, // v_interp_p1_f32 v4, v0, attr0.x
                0xC811_0001,    // v_interp_p2_f32 v4, v1, attr0.x
                0x7E06_0280,    // v_mov_b32 v3, 0
                0x7D88_0490,    // v_cmp_gt_u32 vcc_lo, 16, v2
                0xBE97_3C6A,    // s_and_saveexec_b32 s23, vcc_lo
                0xBF88_0001,    // s_cbranch_execz -> the join
                0x7E02_0302,    // v_mov_b32 v1, v2: the other path's value
                0xBEFE_0317,    // s_mov_b32 exec_lo, s23 (v1 joined with j)
                0x7D82_0494,    // v_cmp_lt_u32 vcc_lo, 20, v2: c
                0xBE96_3C6A,    // s_and_saveexec_b32 s22, vcc_lo
                0xBF88_0005,    // s_cbranch_execz -> the end of the c block
                inner,          // a pause: vcc_lo still holds c
                0xBE94_3C6A,    // s_and_saveexec_b32 s20, vcc_lo
                rewrite,        // j rewritten under it
                0xBEFE_0314,    // s_mov_b32 exec_lo, s20
                0x0606_0501,    // v_add_f32 v3, v1, v2: j read as a number
                0xBEFE_0316,    // s_mov_b32 exec_lo, s22
                0xF800_180F,
                0x0303_0304, // exp mrt0, v4, v3, v3, v3 done vm
                0xBF81_0000,
            ];
            let isg1 = rows(&[("TEXCOORD", 0, false), ("SV_Position", 3, false)], true);
            let osg1 = rows(&[("SV_Target", 16, false)], false);
            emit_pixel_with(&words, vec![texcoord(false)], 1 << 1 | 1 << 8, &isg1, &osg1, lacking)
        };
        const C: u32 = 0xBF80_0000; // s_nop 0: vcc_lo still holds c
        const MOV_J: u32 = 0x7E02_0302; // v_mov_b32 v1, v2
        const MOV_OTHER: u32 = 0x7E0C_0302; // v_mov_b32 v6, v2
        const FMAC_J: u32 = 0x5602_0502; // v_fmac_f32 v1, v2, v2
        let plain = program(C, MOV_J).unwrap();
        assert!(!super::uses_barycentrics(&plain.dxil));
        for (what, inner, rewrite) in [
            ("no rewrite", C, MOV_OTHER),
            ("the rewrite reads the old j", C, FMAC_J),
        ] {
            let Err(e) = program(inner, rewrite) else { panic!("{what}: made") };
            assert!(e.to_string().contains("barycentrics read directly"), "{what}: {e}");
        }
    }

    /// A vertex shader passing `POSITION` through, with its z in every
    /// component of `TEXCOORD0` (row 0, where the pixel programs here take
    /// it).
    #[cfg(windows)]
    fn corner_values() -> Vec<u8> {
        use super::bitcode::{Attr, Term};
        let mut s = super::shader::Shader::new(false);
        let b = s.entry;
        let element = |name: &str, kind, row| SigElement {
            name: name.into(),
            index: 0,
            kind,
            comp: 9,
            interp: if row == 0 { 2 } else { 4 },
            row: Some(row),
            col: 0,
            cols: 4,
            usage: 0xf,
            half: false,
        };
        let mut position = Vec::new();
        for col in 0..4u8 {
            let args = [s.m.i32(0), s.m.i32(0), s.m.i8(col), s.m.undef(s.t.i32)];
            position.push(s.op(b, "loadInput.f32", Attr::ReadNone, s.t.f32, 4, &args));
        }
        for col in 0..4u8 {
            for (id, v) in [(0, position[2]), (1, position[usize::from(col)])] {
                let args = [s.m.i32(id), s.m.i32(0), s.m.i8(col), v];
                s.op(b, "storeOutput.f32", Attr::NoUnwind, s.t.void, 5, &args);
            }
        }
        let mut input = element("POSITION", 0, 0);
        input.interp = 0;
        s.inputs = vec![input];
        s.outputs = vec![element("TEXCOORD", 0, 0), element("SV_Position", 3, 1)];
        s.m.terminate(b, Term::Ret);
        s.finish()
    }

    /// The console's i and j, read as numbers, weigh the second and third
    /// vertex: with them an attribute that differs at each corner comes out
    /// as the host interpolates it.
    #[cfg(windows)]
    #[test]
    fn direct_barycentrics_weigh_the_second_and_third_vertex() {
        use super::host::{Draw, Host};
        let words = [
            0xC808_0000u32, // v_interp_p1_f32 v2, v0, attr0.x
            0xC809_0001,    // v_interp_p2_f32 v2, v1, attr0.x
            0x7E06_0300,    // v_mov_b32 v3, v0
            0x7E08_0301,    // v_mov_b32 v4, v1
            0xF800_180F,
            0x0204_0302, // exp mrt0, v2, v3, v4, v2 done vm
            0xBF81_0000,
        ];
        let isg1 = rows(&[("TEXCOORD", 0, false)], true);
        let osg1 = rows(&[("SV_Target", 16, false)], false);
        let ps = emit_pixel(&words, vec![texcoord(false)], 1 << 1, &isg1, &osg1).unwrap();
        let mut vs = corner_values();
        if let Ok(mut v) = super::validator::Validator::load(
            super::validator::Validator::default_path().as_deref(),
        ) {
            v.validate(&mut vs).unwrap();
        }
        let corner = [0.125f32, 0.25, 0.875];
        #[rustfmt::skip]
        let vertices = [
            -1.0, -1.0, corner[0], 1.0,
            -1.0, 3.0, corner[1], 1.0,
            3.0, -1.0, corner[2], 1.0,
        ];
        let _one = super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let mut ran = 0;
        let mut lacking = 0;
        for warp in [false, true] {
            let Ok(host) = Host::new(warp) else { continue };
            if !host.has_barycentrics() {
                eprintln!("no SV_Barycentrics on the device, warp {warp}; skipped");
                lacking += 1;
                continue;
            }
            let root = host.root_signature_for(&[]).unwrap();
            let pso = host.pipeline_with(&root, &vs, &ps.dxil).unwrap();
            let draw = Draw {
                roots: Vec::new(),
                textures: &[],
                samplers: &[],
                vertices: &vertices,
                stride: 16,
                size: (8, 8),
                mesh_groups: 0,
            };
            let texels = host.draw(&root, &pso, &draw).unwrap();
            for &[value, i, j, _] in &texels {
                let weighed = corner[0] + i * (corner[1] - corner[0]) + j * (corner[2] - corner[0]);
                assert!((value - weighed).abs() < 1e-3, "warp {warp}: {value} for i {i}, j {j}");
            }
            assert!(texels.iter().any(|t| (t[1] - t[2]).abs() > 0.1), "warp {warp}: {texels:?}");
            eprintln!("barycentrics weighed as expected, warp {warp}");
            ran += 1;
        }
        assert!(ran > 0 || lacking > 0, "no device ran the draw");
    }

    /// A pixel export before the `done` one, both under a lane guard (EXEC
    /// narrowed without a branch): the lanes outside it are discarded at the
    /// `done` export, so the first one stores in every lane. With EXEC
    /// restored before the `done` export those lanes would write only the
    /// second target, which stays refused.
    #[test]
    fn an_export_before_a_discarding_done_export_stores_unguarded() {
        let program = |restore: &[u32]| {
            let mut words = vec![
                0xBE80_037Eu32, // s_mov_b32 s0, exec_lo
                0x7C22_0080,    // v_cmpx_lt_f32 exec, 0, v0
                0xF800_000F,
                0x0000_0000, // exp mrt0, v0, v0, v0, v0
            ];
            words.extend(restore);
            words.extend([
                0xF800_181F,
                0x0000_0000, // exp mrt1, v0, v0, v0, v0 done vm
                0xBF81_0000,
            ]);
            let isg1 = rows(&[("SV_Position", 3, false)], true);
            let osg1 = rows(&[("SV_Target", 16, false), ("SV_Target", 16, false)], false);
            emit_pixel(&words, vec![], 1 << 8, &isg1, &osg1)
        };
        program(&[]).unwrap();
        let e = program(&[0xBEFE_0300]).unwrap_err(); // s_mov_b32 exec_lo, s0
        assert!(e.to_string().contains("a conditional export"), "{e}");
    }

    /// The compiler reuses the j register (`v_mov` under a kill's EXEC) and
    /// interpolates in the other lanes: those still hold j, which
    /// structurisation's lane conditions prove. Interpolating in the lanes
    /// the copy ran in stays refused.
    #[test]
    fn an_interpolation_after_j_is_reused_in_other_lanes_translates() {
        let program = |other_lanes: &[u32]| {
            let mut words = vec![
                0xBE80_037Eu32, // s_mov_b32 s0, exec_lo
                0x7C22_0480,    // v_cmpx_lt_f32 exec, 0, v2
                0x7E02_0280,    // v_mov_b32 v1, 0
            ];
            words.extend(other_lanes);
            words.extend([
                0xC80C_0000, // v_interp_p1_f32 v3, v0, attr0.x
                0xC80D_0001, // v_interp_p2_f32 v3, v1, attr0.x
                0xBEFE_0300, // s_mov_b32 exec_lo, s0
                0xF800_180F,
                0x0303_0303, // exp mrt0, v3, v3, v3, v3 done vm
                0xBF81_0000,
            ]);
            let isg1 = rows(&[("TEXCOORD", 0, false), ("SV_Position", 3, false)], true);
            let osg1 = rows(&[("SV_Target", 16, false)], false);
            emit_pixel(&words, vec![texcoord(false)], 1 << 1 | 1 << 8, &isg1, &osg1)
        };
        program(&[0x8A7E_7E00]).unwrap(); // s_andn2_b32 exec_lo, s0, exec_lo
        let e = program(&[]).unwrap_err();
        assert!(e.to_string().contains("computed barycentrics"), "{e}");
    }

    /// Two elements sharing a row, the one at the higher channels listed
    /// first (as console signatures have them): the signature part keeps
    /// them in element order within the row, as the validator does.
    #[test]
    fn elements_sharing_a_row_keep_their_order() {
        let el = |index, col, cols| SigElement {
            name: "TEXCOORD".into(),
            index,
            kind: 0,
            comp: 9,
            interp: 0,
            row: Some(0),
            col,
            cols,
            usage: 0,
            half: false,
        };
        let isg1 = container::signature(&[el(1, 1, 2), el(0, 0, 1)], true);
        let osg1 = rows(&[("SV_Target", 16, false)], false);
        let words = [
            0xC808_0000u32, // v_interp_p1_f32 v2, v0, attr0.x
            0xC809_0001,    // v_interp_p2_f32 v2, v1, attr0.x
            0xF800_180F,
            0x0202_0202, // exp mrt0, v2, v2, v2, v2 done vm
            0xBF81_0000,
        ];
        emit_pixel(&words, vec![texcoord(false)], 1 << 1, &isg1, &osg1).unwrap();
    }

    /// An unread float input packed beside the front face (as console
    /// signatures have it when the float was `nointerpolation`) takes the
    /// row's constant mode: DXIL wants one mode per row.
    #[test]
    fn a_row_keeps_one_interpolation_mode() {
        let el = |name: &str, kind, comp, row, col| SigElement {
            name: name.into(),
            index: 0,
            kind,
            comp,
            interp: 0,
            row: Some(row),
            col,
            cols: 1,
            usage: 0,
            half: false,
        };
        let isg1 = container::signature(
            &[
                el("TEXCOORD", 0, 9, 0, 0),
                el("SV_IsFrontFace", 13, 5, 0, 1),
                el("COLOR", 0, 9, 1, 0),
            ],
            true,
        );
        let osg1 = rows(&[("SV_Target", 16, false)], false);
        let words = [
            0xC808_0000u32, // v_interp_p1_f32 v2, v0, attr0.x
            0xC809_0001,    // v_interp_p2_f32 v2, v1, attr0.x
            0xF800_180F,
            0x0202_0202, // exp mrt0, v2, v2, v2, v2 done vm
            0xBF81_0000,
        ];
        let color = crate::native::PsInput {
            row: 1,
            ..texcoord(false)
        };
        emit_pixel(&words, vec![color], 1 << 1, &isg1, &osg1).unwrap();
    }

    /// The LLVM text `dxc -dumpbin` prints for a DXIL container, when dxc
    /// is installed.
    #[cfg(windows)]
    pub(super) fn dump_dxil(container: &[u8]) -> Option<String> {
        let dxc = match std::env::var_os("VICTORY_PC_DXC") {
            Some(p) => std::path::PathBuf::from(p),
            None => super::validator::Validator::default_path()?.with_file_name("dxc.exe"),
        };
        if !dxc.exists() {
            return None;
        }
        // Tests run side by side in one process: a file for each call.
        static CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let call = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("victory-dump-{}-{call}.dxil", std::process::id());
        let file = std::env::temp_dir().join(name);
        std::fs::write(&file, container).ok()?;
        let out = std::process::Command::new(dxc)
            .arg("-dumpbin")
            .arg(&file)
            .output()
            .ok()?;
        let _ = std::fs::remove_file(&file);
        assert!(
            out.status.success(),
            "dxc -dumpbin failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    #[cfg(windows)]
    #[test]
    fn interpolated_f16_writes_the_op_sel_half_with_modifiers() {
        // p1_f32 v2, v0, attr0.x; then a p2_f16 completing it into v2.
        let p2 = |dst_high: bool, omod: u32, clamp: bool| {
            let vgpr = |n: u32| 256 + n;
            let mut w0 = 0x35u32 << 26 | 0x35au32 << 16 | 2;
            if dst_high {
                w0 |= 1 << 14; // op_sel[3]: the high destination half.
            }
            if clamp {
                w0 |= 1 << 15;
            }
            let w1 = vgpr(1) << 9 | vgpr(2) << 18;
            [w0, w1 | omod << 27]
        };
        let dump = |dst_high: bool, omod: u32, clamp: bool| {
            let [w0, w1] = p2(dst_high, omod, clamp);
            let words = [
                0xC808_0000u32, // v_interp_p1_f32 v2, v0, attr0.x
                w0,
                w1, // v_interp_p2_f16 v2, attr0, v1, v0
                0xF800_180F,
                0x0202_0202, // exp mrt0, v2, v2, v2, v2 done vm
                0xBF81_0000,
            ];
            let native = super::NativeProgram {
                stage: super::HwStage::Ps,
                wave64: false,
                vgprs: 4,
                layout: vec![],
                used: vec![],
                io: crate::native::StageIo::Ps {
                    inputs: vec![crate::native::PsInput {
                        usage: crate::native::Usage::Generic,
                        row: 0,
                        mask: 0b1111,
                        attr: 0,
                        flat: false,
                        fp16: true,
                        pack2: false,
                        row2: 0,
                    }],
                    input_addr: 2,
                    db_shader_control: 0,
                    patches: vec![],
                },
                code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
            };
            let el = |name: &str, kind, usage, half| SigElement {
                name: name.into(),
                index: 0,
                kind,
                comp: 9,
                interp: 0,
                row: Some(0),
                col: 0,
                cols: 4,
                usage,
                half,
            };
            let isg1 = super::container::signature(&[el("TEXCOORD", 0, 0, true)], true);
            let osg1 = super::container::signature(&[el("SV_Target", 16, 15, false)], false);
            let bytes =
                crate::dxbc::build(&[(super::FourCC::ISG1, &isg1), (super::FourCC::OSG1, &osg1)]);
            let c = super::Container::parse(&bytes).unwrap();
            let p = crate::ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
            let st = crate::structure::structure(&p).unwrap();
            let res = crate::resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
            let io = crate::io::raise(&p, &native).unwrap();
            super::emit(&c, &native, &p, &st, &io, &res).unwrap().dxil
        };
        let (Some(low), Some(high)) = (
            dump_dxil(&dump(false, 0, false)),
            dump_dxil(&dump(true, 1, true)),
        ) else {
            eprintln!("no dxc.exe; DXIL check skipped");
            return;
        };
        // The low-half write keeps the destination's high half.
        assert!(low.contains("-65536"), "low write keeps the high half");
        // The high-half write shifts the result up by 16.
        assert!(high.contains("shl i32"), "op_sel[3] writes the high half");
        // omod mul:2 and clamp (dx.op.unary.f32, opcode 7) are applied.
        assert!(high.contains("2.000000e+00"), "omod multiplies by two");
        assert!(
            high.contains("dx.op.unary.f32(i32 7"),
            "clamp saturates the result"
        );
        assert!(!low.contains("dx.op.unary.f32(i32 7"));
    }

    /// A pixel shader reading channel z of an input whose element starts at
    /// w. The channel lookup must check that the channel lies in an element
    /// before subtracting the element's first channel: otherwise, in a
    /// build with overflow checks (tests, debug), any read below an element
    /// that starts at z or w panics, whichever row it is in (a case
    /// random-input testing found).
    #[test]
    fn reading_a_channel_below_an_input_element_does_not_underflow() {
        // v_interp_mov_f32 v3, p0, attr0.z; s_endpgm
        let words = [0xC80E_0202u32, 0xBF81_0000];
        let native = super::NativeProgram {
            stage: super::HwStage::Ps,
            wave64: false,
            vgprs: 4,
            layout: vec![],
            used: vec![],
            io: crate::native::StageIo::Ps {
                inputs: vec![crate::native::PsInput {
                    usage: crate::native::Usage::Generic,
                    row: 0,
                    mask: 0b1000,
                    attr: 0,
                    flat: false,
                    fp16: false,
                    pack2: false,
                    row2: 0,
                }],
                input_addr: 0,
                db_shader_control: 0,
                patches: vec![],
            },
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let w_only = SigElement {
            name: "TEXCOORD".into(),
            index: 0,
            kind: 0,
            comp: 9,
            interp: 0,
            row: Some(0),
            col: 3,
            cols: 1,
            usage: 0,
            half: false,
        };
        let isg1 = super::container::signature(&[w_only], true);
        let bytes = crate::dxbc::build(&[(super::FourCC::ISG1, &isg1)]);
        let c = super::Container::parse(&bytes).unwrap();
        let p = crate::ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
        let st = crate::structure::structure(&p).unwrap();
        let res = crate::resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let io = crate::io::raise(&p, &native).unwrap();
        // Translated or refused with a reason; it must not panic.
        let _ = super::emit(&c, &native, &p, &st, &io, &res);
    }
}
