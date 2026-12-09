//! Scratch memory of emulated mesh pipelines (`pipeline::host`, module
//! notes): one buffer the mesh programs made as compute write their
//! vertices, then their triangles, to; and a table of group numbers, whose
//! entry `n` a compute pass that starts at the title's group `n` reads as
//! its first group's (`victory_shader::emit`, "Mesh shaders as compute").
//!
//! A mesh dispatch runs in chunks of as many groups as the scratch holds:
//! per chunk the compute pass, a barrier, the draw, a barrier back to the
//! common state. So every chunk starts at the scratch's start, and a list
//! leaves the scratch as it found it.
//!
//! The scratch, the table and the commands buffer are one for the whole
//! process: lists recorded on several threads all use them from their
//! start. That holds while `host.rs` waits for each submission before the
//! next runs (lists never run at once); a change to that needs one per
//! list in flight.
//!
//! Indirect mesh calls run in batches ([`run_batch`]): the calls a list
//! makes one after the other wait in its draw state
//! (`crate::draw::State::flush_mesh`) until it records anything else, then
//! their compute passes run together and their draws after, the scratch
//! taken in turn. One by one, each cost two switches between the card's
//! compute and draw work and two waits for the scratch: about a third of a
//! world frame's GPU time went to the emulated mesh passes.
//! shortcut: direct mesh dispatches still run one by one, a drain per
//! chunk. 64 MiB of video memory, made on the first emulated draw.
//! shortcut: an indirect call's records run in one scratch, not in chunks:
//! groups past what it holds (4,228 for 128 vertices of 7 elements and 128
//! triangles) run empty; the GPU counts them ([`Scratch::lost`]) and the
//! count is logged as it grows. Chunk them as direct dispatches are if the
//! count shows.

#[cfg(windows)]
use windows::Win32::Graphics::Direct3D12::*;
#[cfg(windows)]
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

/// Bytes of scratch.
pub(crate) const SCRATCH: u64 = 64 << 20;
/// Entries of the group-number table: one per group a mesh dispatch may
/// have (the console's and the indirect clamp's 65,535) and one more.
pub(crate) const BASES: u32 = 1 << 16;

/// The scratch buffer (default heap, unordered access, common state
/// between uses) and the group-number table (upload heap).
#[cfg(windows)]
pub(crate) struct Scratch {
    pub(crate) buffer: ID3D12Resource,
    pub(crate) bases: ID3D12Resource,
    /// The dispatch and draw records of indirect mesh dispatches
    /// ([`convert`]; default heap, common state between uses).
    pub(crate) commands: ID3D12Resource,
    /// Groups of indirect calls that ran empty, past the scratch: one
    /// dword the converter adds to, in memory the CPU reads (its address).
    pub(crate) lost: (ID3D12Resource, usize),
}

/// The scratch, made once; `None` if the host could not make it.
#[cfg(windows)]
pub(crate) fn scratch() -> Option<&'static Scratch> {
    static SCRATCH_BUFFERS: std::sync::OnceLock<Option<Scratch>> = std::sync::OnceLock::new();
    SCRATCH_BUFFERS
        .get_or_init(|| {
            let made = make();
            if let Err(e) = &made {
                tracing::warn!(error = %e, "no mesh scratch: emulated mesh draws are dropped");
            }
            made.ok()
        })
        .as_ref()
}

#[cfg(windows)]
fn make() -> windows::core::Result<Scratch> {
    let device = &crate::host::host().ok_or_else(windows::core::Error::empty)?.device;
    let buffer = |heap: D3D12_HEAP_TYPE, bytes: u64, flags, state| -> windows::core::Result<ID3D12Resource> {
        let props = D3D12_HEAP_PROPERTIES {
            Type: heap,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: flags,
            ..Default::default()
        };
        let mut made: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a committed buffer.
        unsafe { device.CreateCommittedResource(&props, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut made)? };
        made.ok_or_else(windows::core::Error::empty)
    };
    let scratch = buffer(
        D3D12_HEAP_TYPE_DEFAULT,
        SCRATCH,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_COMMON,
    )?;
    let bases = buffer(
        D3D12_HEAP_TYPE_UPLOAD,
        u64::from(BASES) * BASE_BYTES,
        D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_GENERIC_READ,
    )?;
    let lost = crate::host::host()
        .and_then(|h| h.shared_buffer(4))
        .map(|(b, p)| (b, p as usize))
        .ok_or_else(windows::core::Error::empty)?;
    let commands = buffer(
        D3D12_HEAP_TYPE_DEFAULT,
        u64::from(ONLY_AT + RECORDS * ONLY_RECORD),
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_COMMON,
    )?;
    let mut p = std::ptr::null_mut();
    // SAFETY: an upload buffer of BASES dwords, mapped whole and written
    // once before any list reads it.
    unsafe {
        bases.Map(0, None, Some(&mut p))?;
        let table = std::slice::from_raw_parts_mut(p.cast::<[u32; 4]>(), BASES as usize);
        for (n, entry) in table.iter_mut().enumerate() {
            *entry = [n as u32, 0, 0, 0];
        }
        bases.Unmap(0, None);
    }
    crate::host::name(&scratch, || SCRATCH_NAME.to_owned());
    crate::host::name(&bases, || BASES_NAME.to_owned());
    Ok(Scratch {
        buffer: scratch,
        bases,
        commands,
        lost,
    })
}

/// Records of one indirect mesh dispatch the emulation runs; more run
/// empty.
pub(crate) const RECORDS: u32 = 4096;
/// Bytes of one dispatch record in the commands buffer: the vertices' and
/// triangles' UAVs, the first group's SRV (root views), the group counts.
pub(crate) const DISPATCH_RECORD: u32 = 36;
/// Bytes of one draw record: the vertices' SRV, the index buffer view, the
/// indexed draw's arguments.
pub(crate) const DRAW_RECORD: u32 = 44;
/// Where the draw records start in the commands buffer.
pub(crate) const DRAWS_AT: u32 = RECORDS * DISPATCH_RECORD;
/// Where, in the commands buffer, the scratch bytes taken so far sit: the
/// converters of one batch ([`run_batch`]) take the scratch one after the
/// other from there.
pub(crate) const CURSOR_AT: u32 = DRAWS_AT + RECORDS * DRAW_RECORD;
/// Bytes of one entry of the group base table and of the commands buffer's
/// entries: the first group, then the byte offsets of the dispatch's
/// vertices and triangles in the scratch (`victory_shader::emit`, "Mesh
/// shaders as compute"; the table's are 0).
pub(crate) const BASE_BYTES: u64 = 16;
/// Where the commands buffer's entries sit, one a record slot, which a
/// compute pass with its views bound to the scratch's start reads.
pub(crate) const ENTRIES_AT: u32 = CURSOR_AT + 16;
/// Where the dispatch-only records sit (the group counts alone), one a slot.
pub(crate) const ONLY_AT: u32 = ENTRIES_AT + RECORDS * BASE_BYTES as u32;
/// Bytes of one dispatch-only record.
pub(crate) const ONLY_RECORD: u32 = 12;

/// Turns mesh dispatch records into the compute pass's dispatch records
/// and the draw pass's draw records. One lane walks the records in order,
/// bounding each as `crate::indirect`'s clamp does (at most 65,535 groups,
/// one-dimensional, charged to the list's budget at 128 threads a group;
/// the first record that does not fit takes what is left), so no clamp
/// runs before it: record `r`'s groups take the scratch from where record
/// `r - 1`'s end (its vertices, then its triangles); a record whose groups
/// do not fit, past the budget or past the count, runs empty. The title's
/// records are read, not written. Its records go from slot `first_slot` of
/// the commands buffer; `chained`: the scratch is taken after what the
/// batch's converters before took (the cursor word), not from its start.
/// `capacity` is in bytes. Converters of one batch run at once: the
/// scratch is taken and the budget charged by atomics.
#[cfg(windows)]
const CONVERT: &str = r#"
#define RS "RootConstants(num32BitConstants=15, b0), UAV(u0), UAV(u1), UAV(u2), UAV(u3), UAV(u4), UAV(u5)"
cbuffer Call : register(b0) {
    uint stride; uint records; uint counted; uint vertex_bytes;
    uint index_bytes; uint capacity; uint primitives; uint scratch_lo;
    uint scratch_hi; uint bases_lo; uint bases_hi; uint draws_at;
    // `crate::indirect`'s: no list budget (`VICTORY_OFF=budget`).
    uint unbounded;
    uint first_slot; uint chained;
};
// Read as words: Wine's HLSL compiler has no Load or InterlockedAdd method
// on a read-write byte address buffer (stores it has).
RWStructuredBuffer<uint> args : register(u0);
RWStructuredBuffer<uint> count : register(u1);
RWByteAddressBuffer commands : register(u2);
// Groups that ran empty, past the scratch, in all calls so far.
RWStructuredBuffer<uint> lost : register(u3);
// The list's indirect work so far (`crate::indirect`'s budget word).
RWStructuredBuffer<uint> budget : register(u4);
// Scratch bytes the batch's converters took so far.
RWStructuredBuffer<uint> cursor : register(u5);
static const uint BUDGET = 1u << 27;
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void main() {
    uint n = records;
    if (counted != 0) {
        n = min(count[0], records);
    }
    uint group = vertex_bytes + index_bytes;
    // The batch's first converter starts the scratch; the others, run
    // after it with no barrier between them (`run_batch`), take theirs and
    // charge the budget by atomics, in any order.
    if (chained == 0) {
        cursor[0] = 0;
    }
    bool spent = unbounded == 0 && budget[0] >= BUDGET;
    uint past = 0;
    for (uint r = 0; r < records; r++) {
        uint at3 = r * (stride / 4);
        // One-dimensional: the other two counts mean nothing (`crate::indirect`).
        uint x = r < n && !spent ? min(args[at3], 65535u) : 0;
        if (x != 0 && unbounded == 0) {
            uint before;
            InterlockedAdd(budget[0], x * 128, before);
            if (before >= BUDGET || x * 128 > BUDGET - before) {
                // The first record that does not fit runs empty, and those
                // after it too.
                x = 0;
                spent = true;
                InterlockedMax(budget[0], BUDGET);
            }
        }
        // Scratch bytes taken before this record's.
        uint used = cursor[0];
        [allow_uav_condition]
        while (x != 0) {
            if (used > capacity || x > (capacity - used) / group) {
                past += x;
                x = 0;
                break;
            }
            uint seen;
            InterlockedCompareExchange(cursor[0], used, used + x * group, seen);
            if (seen == used) {
                break;
            }
            used = seen;
        }
        uint vertices = scratch_lo + used;
        uint vertices_hi = scratch_hi + (vertices < scratch_lo ? 1 : 0);
        uint indices = vertices + x * vertex_bytes;
        uint indices_hi = vertices_hi + (indices < vertices ? 1 : 0);
        uint at = (first_slot + r) * 36;
        commands.Store4(at, uint4(vertices, vertices_hi, indices, indices_hi));
        commands.Store4(at + 16, uint4(bases_lo, bases_hi, x, 1));
        commands.Store(at + 32, 1);
        at = draws_at + (first_slot + r) * 44;
        commands.Store4(at, uint4(vertices, vertices_hi, indices, indices_hi));
        // R32_UINT is DXGI format 42.
        commands.Store4(at + 16, uint4(x * index_bytes, 42, x * primitives * 3, 1));
        commands.Store3(at + 32, uint3(0, 0, 0));
        // The same call for a compute pass whose views are bound to the
        // scratch's start: its entry (first group, vertices' and triangles'
        // offsets) and a record of the group counts alone.
        uint slots = draws_at / 36;
        uint entries_at = draws_at + slots * 44 + 16;
        commands.Store4(entries_at + (first_slot + r) * 16, uint4(0, used, used + x * vertex_bytes, 0));
        commands.Store3(entries_at + slots * 16 + (first_slot + r) * 12, uint3(x, 1, 1));
    }
    if (past != 0) {
        uint before;
        InterlockedAdd(lost[0], past, before);
    }
}
"#;

#[cfg(windows)]
struct Converter {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

// SAFETY: D3D12 objects are free-threaded.
#[cfg(windows)]
unsafe impl Send for Converter {}
// SAFETY: as above.
#[cfg(windows)]
unsafe impl Sync for Converter {}

#[cfg(windows)]
fn converter() -> Option<&'static Converter> {
    static CONVERTER: std::sync::OnceLock<Option<Converter>> = std::sync::OnceLock::new();
    CONVERTER
        .get_or_init(|| match make_converter() {
            Ok(c) => Some(c),
            Err(e) => {
                tracing::warn!(error = %e, "no mesh record converter: emulated indirect mesh dispatches dropped");
                None
            }
        })
        .as_ref()
}

#[cfg(windows)]
fn make_converter() -> windows::core::Result<Converter> {
    use windows::core::s;
    let device = &crate::host::host().ok_or_else(windows::core::Error::empty)?.device;
    let (root, pso) = crate::rootsig::compute_pipeline(device, CONVERT, s!("mesh records"), 0, "mesh record converter")?;
    crate::host::name(&pso, || CONVERTER_NAME.into());
    Ok(Converter { root, pso })
}

/// Names a frame capture knows the converter and its buffers by
/// (`crate::replay`): its root constants hold the buffers' GPU addresses
/// (`CONVERTER_ADDRESSES`), which a replay made at other addresses rewrites.
pub(crate) const CONVERTER_NAME: &str = "victory: mesh records";
pub(crate) const SCRATCH_NAME: &str = "mesh scratch";
pub(crate) const BASES_NAME: &str = "mesh group bases";
/// Where, in the converter's root constants, the scratch's and the group
/// base table's addresses sit (low word, then high word).
#[cfg(feature = "diagnostics")]
pub(crate) const CONVERTER_ADDRESSES: [usize; 2] = [7, 9];
/// Bytes of the group base table.
#[cfg(feature = "diagnostics")]
pub(crate) const BASES_BYTES: u64 = BASES as u64 * BASE_BYTES;

/// The converter's code, as its pipeline is made from it: a capture made
/// before the pipeline was named knows it by these bytes.
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn converter_code() -> Option<Vec<u8>> {
    crate::rootsig::compile_compute(CONVERT, windows::core::s!("mesh records"), 0, "mesh record converter").ok()
}

/// Records, in `list`, the conversion of `records` mesh dispatch records
/// `stride` bytes apart at host address `args` (unordered access), their
/// count at `count` if given (likewise), into the commands buffer from
/// record slot `first_slot`; the records are bounded and charged to the
/// list's budget as they are read ([`CONVERT`]). `layout`: vertex bytes and
/// triangles per group, scratch bytes there are; `chained`: the scratch is
/// taken after what the batch's converters before took. The commands buffer is
/// in unordered access, and stays so. Replaces the list's compute root
/// signature and pipeline. False without the converter or the list's
/// budget.
#[cfg(windows)]
fn convert(
    list: &crate::host::HostList,
    scratch: &Scratch,
    (args, count): (u64, Option<u64>),
    (stride, records, first_slot, chained): (u32, u32, u32, bool),
    (vertex_bytes, primitives, capacity): (u32, u32, u32),
) -> bool {
    let (Some(c), Some(budget)) = (converter(), list.budget()) else {
        return false;
    };
    let l = &list.list;
    // SAFETY: live buffers.
    let (base, bases, commands) = unsafe {
        (scratch.buffer.GetGPUVirtualAddress(), scratch.bases.GetGPUVirtualAddress(), scratch.commands.GetGPUVirtualAddress())
    };
    let constants = [
        stride,
        records,
        u32::from(count.is_some()),
        vertex_bytes,
        primitives * 12,
        capacity,
        primitives,
        base as u32,
        (base >> 32) as u32,
        bases as u32,
        (bases >> 32) as u32,
        DRAWS_AT,
        u32::from(!crate::switch::kept("budget")),
        first_slot,
        u32::from(chained),
    ];
    // SAFETY: an open list; our root signature, pipeline and buffers, and
    // title buffers' host copies the caller's list holds.
    unsafe {
        l.SetComputeRootSignature(&c.root);
        l.SetPipelineState(&c.pso);
        l.SetComputeRoot32BitConstants(0, constants.len() as u32, constants.as_ptr().cast(), 0);
        l.SetComputeRootUnorderedAccessView(1, args);
        l.SetComputeRootUnorderedAccessView(2, count.unwrap_or(args));
        l.SetComputeRootUnorderedAccessView(3, commands);
        l.SetComputeRootUnorderedAccessView(4, scratch.lost.0.GetGPUVirtualAddress());
        l.SetComputeRootUnorderedAccessView(5, budget);
        l.SetComputeRootUnorderedAccessView(6, commands + u64::from(CURSOR_AT));
        l.Dispatch(1, 1, 1);
    }
    true
}

/// The command signatures of an emulated mesh pipeline's indirect
/// dispatches: the compute pass's (root signature `compute`, root
/// parameters of the vertices' and triangles' UAVs and the first group's
/// SRV) and the draw pass's (root signature `draw`, parameter of the
/// vertices' SRV), for the records [`convert`] writes.
#[cfg(windows)]
pub(crate) fn signatures(
    device: &ID3D12Device,
    (compute, [vertices, triangles, first]): (&ID3D12RootSignature, [u32; 3]),
    (draw, drawn): (&ID3D12RootSignature, u32),
) -> windows::core::Result<(ID3D12CommandSignature, ID3D12CommandSignature)> {
    let view = |kind, index| {
        let mut a = D3D12_INDIRECT_ARGUMENT_DESC {
            Type: kind,
            ..Default::default()
        };
        // Every view argument's description is its root parameter index.
        a.Anonymous.ShaderResourceView.RootParameterIndex = index;
        a
    };
    let plain = |kind| D3D12_INDIRECT_ARGUMENT_DESC {
        Type: kind,
        ..Default::default()
    };
    let make = |root: &ID3D12RootSignature, stride, arguments: &[D3D12_INDIRECT_ARGUMENT_DESC]| {
        let desc = D3D12_COMMAND_SIGNATURE_DESC {
            ByteStride: stride,
            NumArgumentDescs: arguments.len() as u32,
            pArgumentDescs: arguments.as_ptr(),
            NodeMask: 0,
        };
        let mut signature: Option<ID3D12CommandSignature> = None;
        // SAFETY: the description points at live arguments.
        unsafe { device.CreateCommandSignature(&desc, root, &mut signature)? };
        signature.ok_or_else(windows::core::Error::empty)
    };
    let dispatch = make(
        compute,
        DISPATCH_RECORD,
        &[
            view(D3D12_INDIRECT_ARGUMENT_TYPE_UNORDERED_ACCESS_VIEW, vertices),
            view(D3D12_INDIRECT_ARGUMENT_TYPE_UNORDERED_ACCESS_VIEW, triangles),
            view(D3D12_INDIRECT_ARGUMENT_TYPE_SHADER_RESOURCE_VIEW, first),
            plain(D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH),
        ],
    )?;
    let drawing = make(
        draw,
        DRAW_RECORD,
        &[
            view(D3D12_INDIRECT_ARGUMENT_TYPE_SHADER_RESOURCE_VIEW, drawn),
            plain(D3D12_INDIRECT_ARGUMENT_TYPE_INDEX_BUFFER_VIEW),
            plain(D3D12_INDIRECT_ARGUMENT_TYPE_DRAW_INDEXED),
        ],
    )?;
    Ok((dispatch, drawing))
}

/// What the passes of an emulated mesh pipeline record with: its scratch
/// layout and our root parameters of the scratch views.
#[cfg(windows)]
pub(crate) struct Layout {
    /// Bytes per vertex; vertex and primitive slots per group.
    pub(crate) stride: u32,
    pub(crate) max_vertices: u32,
    pub(crate) max_primitives: u32,
    /// The compute pass's vertices' and triangles' UAVs and first group's
    /// SRV.
    pub(crate) compute: [u32; 3],
    /// The draw pass's vertices' SRV.
    pub(crate) draw: u32,
}

#[cfg(windows)]
const READ: D3D12_RESOURCE_STATES =
    D3D12_RESOURCE_STATES(D3D12_RESOURCE_STATE_INDEX_BUFFER.0 | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE.0);

/// Records a mesh dispatch of `groups` groups in chunks of `per_chunk`:
/// per chunk `bind(true)` binds the compute pass (its title root
/// arguments), the chunk's vertices and triangles are made, `bind(false)`
/// binds the draw pass and they are drawn as an indexed triangle list. The
/// list's topology is a triangle list after. False if a pass could not be
/// bound (earlier chunks were drawn).
#[cfg(windows)]
pub(crate) fn run_direct(
    list: &crate::host::HostList,
    scratch: &Scratch,
    layout: &Layout,
    (groups, per_chunk): (u32, u32),
    mut bind: impl FnMut(bool) -> bool,
) -> bool {
    let l = &list.list;
    list.gpu_op();
    // SAFETY: live buffers.
    let (base, bases) = unsafe { (scratch.buffer.GetGPUVirtualAddress(), scratch.bases.GetGPUVirtualAddress()) };
    let [vertices, triangles, first_group] = layout.compute;
    for (first, n) in chunks(groups, per_chunk) {
        if !bind(true) {
            return false;
        }
        let indices = base + u64::from(n) * u64::from(layout.max_vertices) * u64::from(layout.stride);
        // SAFETY: an open list with the compute pass bound; the scratch and
        // the table live for good.
        unsafe {
            l.SetComputeRootUnorderedAccessView(vertices, base);
            l.SetComputeRootUnorderedAccessView(triangles, indices);
            l.SetComputeRootShaderResourceView(first_group, bases + u64::from(first) * BASE_BYTES);
            l.ResourceBarrier(&[crate::host::transition(
                &scratch.buffer,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            )]);
            #[cfg(feature = "diagnostics")]
            list.note_mesh_work(&format!("compute, {n} groups"));
            l.Dispatch(n, 1, 1);
            l.ResourceBarrier(&[crate::host::transition(&scratch.buffer, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, READ)]);
        }
        let ready = bind(false);
        // SAFETY: as above, with the draw pass bound when `ready`.
        unsafe {
            if ready {
                l.SetGraphicsRootShaderResourceView(layout.draw, base);
                l.IASetIndexBuffer(Some(&D3D12_INDEX_BUFFER_VIEW {
                    BufferLocation: indices,
                    SizeInBytes: n * layout.max_primitives * 12,
                    Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_UINT,
                }));
                l.IASetPrimitiveTopology(windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                #[cfg(feature = "diagnostics")]
                list.note_mesh_work(&format!("draw, {n} groups"));
                l.DrawIndexedInstanced(n * layout.max_primitives * 3, 1, 0, 0, 0);
            }
            l.ResourceBarrier(&[crate::host::transition(&scratch.buffer, READ, D3D12_RESOURCE_STATE_COMMON)]);
        }
        if !ready {
            return false;
        }
    }
    true
}

/// Records indirect mesh dispatches: `max` records `stride` bytes apart at
/// host address `args` (unordered access; bounded by [`convert`]), their
/// count at `count` if given, become dispatch and draw records ([`convert`]); then
/// `bind(true)` binds the compute pass, which runs the dispatches, and
/// `bind(false)` the draw pass, which runs the draws (`signatures`:
/// [`signatures`]). Replaces the list's compute pipeline; its topology is a
/// triangle list after. The step that could not be recorded, if one.
#[cfg(windows)]
pub(crate) fn run_indirect(
    list: &crate::host::HostList,
    scratch: &Scratch,
    layout: &Layout,
    (dispatches, draws): (&ID3D12CommandSignature, &ID3D12CommandSignature),
    (args, count): (u64, Option<u64>),
    (stride, max): (u32, u32),
    mut bind: impl FnMut(bool) -> bool,
) -> Result<(), &'static str> {
    let one = Indirect { layout, signatures: (dispatches, draws), args: (args, count), records: (stride, max) };
    run_batch(list, scratch, &[one], |_, compute| bind(compute)).remove(0)
}

/// The command signature of the dispatch-only records ([`ONLY_AT`]): the
/// group counts alone, so it sets no root argument (on some GPUs an
/// indirect call whose records set one costs several times a dispatch;
/// `constprobe`). Unless `VICTORY_OFF=mesh_only` (read at each call, so
/// `VICTORY_ALTERNATE` can take turns).
#[cfg(windows)]
fn dispatch_only() -> Option<&'static ID3D12CommandSignature> {
    if !crate::switch::kept("mesh_only") {
        return None;
    }
    struct Signature(ID3D12CommandSignature);
    // SAFETY: D3D12 objects are free-threaded.
    unsafe impl Send for Signature {}
    // SAFETY: as above.
    unsafe impl Sync for Signature {}
    static ONLY: std::sync::OnceLock<Option<Signature>> = std::sync::OnceLock::new();
    ONLY.get_or_init(|| {
        let device = &crate::host::host()?.device;
        let args = [D3D12_INDIRECT_ARGUMENT_DESC { Type: D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH, ..Default::default() }];
        let desc = D3D12_COMMAND_SIGNATURE_DESC { ByteStride: ONLY_RECORD, NumArgumentDescs: 1, pArgumentDescs: args.as_ptr(), NodeMask: 0 };
        let mut out: Option<ID3D12CommandSignature> = None;
        // SAFETY: the description points at a live argument; no root
        // argument, so no root signature.
        unsafe { device.CreateCommandSignature(&desc, None, &mut out) }.ok()?;
        out.map(Signature)
    })
    .as_ref()
    .map(|s| &s.0)
}

/// The commands buffer's state while the calls' passes run: their
/// arguments, and the entries compute passes read ([`ENTRIES_AT`]).
#[cfg(windows)]
const COMMANDS_READ: D3D12_RESOURCE_STATES =
    D3D12_RESOURCE_STATES(D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT.0 | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE.0);

/// One indirect mesh call of a batch ([`run_batch`]), as [`run_indirect`]
/// takes it.
#[cfg(windows)]
pub(crate) struct Indirect<'a> {
    pub(crate) layout: &'a Layout,
    pub(crate) signatures: (&'a ID3D12CommandSignature, &'a ID3D12CommandSignature),
    pub(crate) args: (u64, Option<u64>),
    pub(crate) records: (u32, u32),
}

/// Record slots a call of at most `max` records takes in the commands
/// buffer (at most [`RECORDS`]; more run empty).
pub(crate) fn slots(max: u32) -> u32 {
    max.min(RECORDS)
}

/// Records indirect mesh calls as [`run_indirect`] does one, all of them at
/// once: their conversions, the first starting the scratch, the others
/// after it at once, each taking scratch and record slots of its own; then
/// every compute pass (`bind(i, true)` binds call `i`'s), with no barrier
/// between them; then every draw (`bind(i, false)`). The card switches
/// between its compute and draw work and waits for the scratch twice a
/// batch, not twice a call (a frame has thousands of emulated mesh calls in
/// runs of tens to hundreds). The calls' slots together are at most
/// [`RECORDS`] (the caller's to keep); groups past the scratch run empty
/// and are counted ([`Scratch::lost`]). Each call's result as
/// [`run_indirect`]'s.
#[cfg(windows)]
pub(crate) fn run_batch(
    list: &crate::host::HostList,
    scratch: &Scratch,
    calls: &[Indirect],
    mut bind: impl FnMut(usize, bool) -> bool,
) -> Vec<Result<(), &'static str>> {
    list.gpu_op();
    if calls.iter().any(|c| c.records.1 > RECORDS) {
        static PAST: std::sync::Once = std::sync::Once::new();
        PAST.call_once(|| tracing::warn!("indirect mesh dispatches past 4,096 records run empty"));
    }
    note_lost(scratch);
    let l = &list.list;
    // SAFETY: an open list and our live buffer. Earlier shader writes (the
    // title's record passes) first.
    unsafe {
        l.ResourceBarrier(&[
            crate::indirect::uav_barrier(),
            crate::host::transition(&scratch.commands, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
        ]);
    }
    #[cfg(feature = "diagnostics")]
    list.note_mesh_work(&format!("record conversions, {} calls", calls.len()));
    let mut results: Vec<Result<(), &'static str>> = Vec::with_capacity(calls.len());
    let mut first: Vec<u32> = Vec::with_capacity(calls.len());
    let mut slot = 0;
    for (i, c) in calls.iter().enumerate() {
        let (stride, max) = c.records;
        let records = slots(max);
        let per_group = c.layout.stride * c.layout.max_vertices + c.layout.max_primitives * 12;
        let capacity = groups_per_chunk(c.layout.stride, c.layout.max_vertices, c.layout.max_primitives) * per_group;
        let layout = (c.layout.stride * c.layout.max_vertices, c.layout.max_primitives, capacity);
        if i == 1 {
            // The cursor the first one started; the others take the scratch
            // and charge the budget by atomics, in any order ([`CONVERT`]).
            // SAFETY: an open list.
            unsafe { l.ResourceBarrier(&[crate::indirect::uav_barrier()]) };
        }
        let converted = slot + records <= RECORDS && convert(list, scratch, c.args, (stride, records, slot, i > 0), layout);
        results.push(if converted { Ok(()) } else { Err("no mesh record converter") });
        first.push(slot);
        slot += records;
    }
    // SAFETY: an open list and our live buffers.
    unsafe {
        l.ResourceBarrier(&[
            crate::host::transition(&scratch.commands, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, COMMANDS_READ),
            crate::host::transition(&scratch.buffer, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
        ]);
    }
    for (i, c) in calls.iter().enumerate() {
        if results[i].is_err() {
            continue;
        }
        if !bind(i, true) {
            results[i] = Err("compute pass not bound");
            continue;
        }
        let records = slots(c.records.1);
        #[cfg(feature = "diagnostics")]
        list.note_mesh_work(&format!("indirect compute, {records} records"));
        // Timing probe (`VICTORY_OFF=probe_mesh_work`, or alternated): the
        // batch's conversions and barriers run, its compute passes and
        // draws do not, so the frame's difference from no mesh calls at all
        // (`probe_mesh`) is what the batches' barriers cost.
        #[cfg(feature = "diagnostics")]
        if !crate::switch::kept("probe_mesh_work") {
            continue;
        }
        match dispatch_only() {
            // One record: its views bound here, to the scratch's start and
            // the slot's entry, and a record of the group counts alone.
            Some(only) if records == 1 => {
                let [vertices, triangles, first_group] = c.layout.compute;
                // SAFETY: an open list with the compute pass bound; our
                // buffers live for good.
                unsafe {
                    let (base, commands) = (scratch.buffer.GetGPUVirtualAddress(), scratch.commands.GetGPUVirtualAddress());
                    l.SetComputeRootUnorderedAccessView(vertices, base);
                    l.SetComputeRootUnorderedAccessView(triangles, base);
                    l.SetComputeRootShaderResourceView(first_group, commands + u64::from(ENTRIES_AT) + u64::from(first[i]) * BASE_BYTES);
                    l.ExecuteIndirect(only, 1, &scratch.commands, u64::from(ONLY_AT + first[i] * ONLY_RECORD), None, 0);
                    // Timing probe (`VICTORY_OFF=probe_mesh_compute_once`, or
                    // alternated): each call's groups run twice, writing
                    // the same scratch, so the frame's difference is what
                    // the mesh programs' compute work costs.
                    #[cfg(feature = "diagnostics")]
                    if !crate::switch::kept("probe_mesh_compute_once") {
                        l.ExecuteIndirect(only, 1, &scratch.commands, u64::from(ONLY_AT + first[i] * ONLY_RECORD), None, 0);
                    }
                }
            }
            // SAFETY: an open list with the compute pass bound; our buffers
            // live for good.
            _ => unsafe { l.ExecuteIndirect(c.signatures.0, records, &scratch.commands, u64::from(first[i] * DISPATCH_RECORD), None, 0) },
        }
    }
    // SAFETY: as above.
    unsafe { l.ResourceBarrier(&[crate::host::transition(&scratch.buffer, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, READ)]) };
    for (i, c) in calls.iter().enumerate() {
        if results[i].is_err() {
            continue;
        }
        if !bind(i, false) {
            results[i] = Err("draw pass not bound");
            continue;
        }
        let records = slots(c.records.1);
        // As in the compute passes' loop.
        #[cfg(feature = "diagnostics")]
        if !crate::switch::kept("probe_mesh_work") {
            continue;
        }
        // SAFETY: an open list with the draw pass bound; our buffers live
        // for good.
        unsafe {
            l.IASetPrimitiveTopology(windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            #[cfg(feature = "diagnostics")]
            list.note_mesh_work(&format!("indirect draw, {records} records"));
            l.ExecuteIndirect(c.signatures.1, records, &scratch.commands, u64::from(DRAWS_AT + first[i] * DRAW_RECORD), None, 0);
            // Timing probe (`VICTORY_OFF=probe_mesh_draw_once`, or
            // alternated): each call is drawn twice (blended targets come
            // out wrong), so the frame's difference is what the mesh draws
            // cost.
            #[cfg(feature = "diagnostics")]
            if !crate::switch::kept("probe_mesh_draw_once") {
                l.ExecuteIndirect(c.signatures.1, records, &scratch.commands, u64::from(DRAWS_AT + first[i] * DRAW_RECORD), None, 0);
            }
        }
    }
    // SAFETY: an open list and our live buffers.
    unsafe {
        l.ResourceBarrier(&[
            crate::host::transition(&scratch.buffer, READ, D3D12_RESOURCE_STATE_COMMON),
            crate::host::transition(&scratch.commands, COMMANDS_READ, D3D12_RESOURCE_STATE_COMMON),
        ]);
    }
    results
}

/// Logs the groups indirect calls lost past the scratch, each time the
/// count (as the GPU left it after the lists that ran) has doubled.
#[cfg(windows)]
fn note_lost(scratch: &Scratch) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(1);
    // SAFETY: a dword of mapped memory that lives for good; the GPU adds
    // to it, so it is read as it is.
    let lost = unsafe { (scratch.lost.1 as *const u32).read_volatile() };
    let next = NEXT.load(Ordering::Relaxed);
    if lost >= next && NEXT.compare_exchange(next, lost.saturating_mul(2), Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        tracing::warn!(groups = lost, "indirect mesh groups past the scratch ran empty (so far)");
    }
}

/// Groups of a mesh program the scratch holds at once (vertex bytes and
/// slots per group as its layout says); 0 if not one.
pub(crate) fn groups_per_chunk(stride: u32, max_vertices: u32, max_primitives: u32) -> u32 {
    let per_group = u64::from(max_vertices) * u64::from(stride) + u64::from(max_primitives) * 12;
    match per_group {
        0 => 0,
        n => (SCRATCH / n).min(u64::from(BASES - 1)) as u32,
    }
}

/// A dispatch of `groups` groups as chunks of at most `per_chunk`: (first
/// group, groups).
pub(crate) fn chunks(groups: u32, per_chunk: u32) -> impl Iterator<Item = (u32, u32)> {
    let step = per_chunk.max(1);
    (0..groups.div_ceil(step)).map(move |k| (k * step, step.min(groups - k * step)))
}

/// Of one dispatch of the converter: what it would read or write outside
/// its buffers (the shader checks nothing). `constants` as dispatched (see
/// `CONVERT`), and the bytes its root views reach: the records, their
/// count, the commands it writes and the lost-groups word.
#[cfg(any(test, feature = "diagnostics"))]
pub(crate) fn outside(constants: &[u32], args: u64, count: u64, commands: u64, lost: u64, budget: Option<u64>) -> Vec<String> {
    let word = |i: usize| u64::from(constants.get(i).copied().unwrap_or(0));
    let (stride, records, counted, draws_at, first_slot) = (word(0), word(1), word(2), word(11), word(13));
    let mut bad = Vec::new();
    if records > 0 {
        let end = ((records - 1) * (stride / 4) + 1) * 4;
        if end > args {
            bad.push(format!(
                "{records} records {stride} bytes apart reach {end:#x}, past the records' end ({args:#x})"
            ));
        }
    }
    if counted != 0 && count < 4 {
        bad.push(format!("the count word is past its buffer's end ({count:#x} bytes)"));
    }
    for (what, end) in [("dispatch", (first_slot + records) * 36), ("draw", draws_at + (first_slot + records) * 44)] {
        if records > 0 && end > commands {
            bad.push(format!("its {what} commands reach {end:#x}, past the commands' end ({commands:#x})"));
        }
    }
    if lost < 4 {
        bad.push(format!("the lost-groups word is past its buffer's end ({lost:#x} bytes)"));
    }
    // A converter that charges no budget has no view of it.
    if budget.is_some_and(|b| b < 4) {
        bad.push(format!("the budget word is past its buffer's end ({:#x} bytes)", budget.unwrap_or(0)));
    }
    bad
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_conversion_past_its_buffers_is_named() {
        let mut c = [0u32; 12];
        (c[0], c[1], c[11]) = (12, 4, 4 * 36);
        let fits = 4 * 36 + 4 * 44;
        assert!(super::outside(&c, 3 * 12 + 4, 0, fits, 4, Some(4)).is_empty());
        assert!(super::outside(&c, 3 * 12, 0, fits, 4, Some(4))[0].contains("records' end"));
        assert!(super::outside(&c, 40, 0, fits - 4, 4, Some(4))[0].contains("draw commands"));
        c[2] = 1;
        assert!(super::outside(&c, 40, 0, fits, 4, Some(4))[0].contains("count word"));
        assert!(super::outside(&c, 40, 4, fits, 0, Some(4))[0].contains("lost-groups"));
        assert!(super::outside(&c, 40, 4, fits, 4, Some(0))[0].contains("budget word"));
        assert!(super::outside(&c, 40, 4, fits, 4, None).is_empty(), "a capture's converter of before the budget");
    }

    use super::*;

    #[test]
    fn chunks_cover_the_dispatch_in_order() {
        assert_eq!(chunks(10, 4).collect::<Vec<_>>(), [(0, 4), (4, 4), (8, 2)]);
        assert_eq!(chunks(8, 4).collect::<Vec<_>>(), [(0, 4), (4, 4)]);
        assert_eq!(chunks(3, 100).collect::<Vec<_>>(), [(0, 3)]);
        assert_eq!(chunks(0, 4).count(), 0);
        // The largest dispatch, in chunks the table numbers.
        let all: Vec<_> = chunks(65_535, 4_000).collect();
        assert_eq!(all.iter().map(|c| c.1).sum::<u32>(), 65_535);
        assert!(all.iter().all(|&(first, _)| first < BASES));
    }

    #[test]
    fn chunks_fit_the_scratch() {
        // The title's usual program: 128 vertices of 7 elements, 128
        // triangles: 15,872 bytes a group.
        let n = groups_per_chunk(7 * 16, 128, 128);
        assert_eq!(n, 4_228);
        assert!(u64::from(n) * (128 * 112 + 128 * 12) <= SCRATCH);
        // The host's largest: 256 vertices of 32 elements.
        assert!(groups_per_chunk(32 * 16, 256, 256) >= 1);
        // Tiny groups stop at the table's last entry.
        assert_eq!(groups_per_chunk(16, 1, 1), BASES - 1);
        assert_eq!(groups_per_chunk(0, 0, 0), 0);
    }
}

/// The emulated passes on the host GPU, with pipelines made as
/// `pipeline::host` makes them: a one-wave mesh program whose lanes all
/// export the full-screen triangle (0, 1, 2) and, as vertex `lane`, the
/// position (4 (lane & 1) - 1, 2 (lane & 2) - 1, group number, 1); depth
/// clipping off, so every group draws. Runs on the adapter `host()` takes
/// (the hardware one; WARP with `VICTORY_D3D12_WARP=1` and diagnostics).
#[cfg(all(test, windows))]
pub(crate) mod gpu_tests {
    use super::*;
    use crate::host::{Host, HostList};
    use victory_shader::emit::{MESH_SPACE, Options};
    use victory_shader::native::{HwStage, MeshIo, NativeProgram, StageIo};
    use victory_shader::Container;
    use windows::Win32::Graphics::Dxgi::Common::*;

    const LANES: u32 = 32;
    /// The scratch is one: one test at a time.
    static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
    const SIZE: u32 = 16;

    /// The console container (its output signature: SV_Position) and the
    /// mesh program, as a mesh shader or made as compute.
    pub(crate) fn program(mesh_as_compute: bool) -> (Vec<u8>, victory_shader::emit::HostShader) {
        let words = [
            0x7E00_0505u32, // v_readfirstlane_b32 s0, v5
            0x7E0C_0C00,    // v_cvt_f32_u32 v6, s0
            0xD765_0001,    // v_mbcnt_lo_u32_b32 v1, -1, 0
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
            0x7E12_02FF, // v_mov_b32 v9, triangle (0, 1, 2)
            1 << 10 | 2 << 20,
            0xF800_0941, // exp prim v9, off, off, off done
            0x0000_0009,
            0xF800_08CF, // exp pos0 v4, v5, v6, v7 done
            0x0706_0504,
            0xBF81_0000, // s_endpgm
        ];
        let native = NativeProgram {
            stage: HwStage::Ms,
            wave64: false,
            vgprs: 10,
            layout: vec![],
            used: vec![],
            io: StageIo::Ms(MeshIo {
                outputs: vec![],
                clip_cntl: 0,
                threads: LANES,
                max_vertices: LANES,
                max_primitives: LANES,
                topology: 2,
                lds_bytes: 0,
            }),
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        // One element: SV_Position (system value 1), float, register 0, xyzw.
        let mut osg1 = Vec::new();
        for w in [1u32, 8, 0, 40, 0, 1, 3, 0, 0xF, 0] {
            osg1.extend(w.to_le_bytes());
        }
        osg1.extend(b"SV_Position\0");
        // A DXBC container of that one part (header, one offset, the part).
        let mut container = b"DXBC".to_vec();
        container.extend([0; 16]);
        for w in [1u32, (0x24 + 8 + osg1.len()) as u32, 1, 0x24] {
            container.extend(w.to_le_bytes());
        }
        container.extend(b"OSG1");
        container.extend((osg1.len() as u32).to_le_bytes());
        container.extend(&osg1);
        let c = Container::parse(&container).unwrap();
        let p = victory_shader::ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
        let st = victory_shader::structure::structure(&p).unwrap();
        let res = victory_shader::resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let io = victory_shader::io::raise(&p, &native).unwrap();
        let options = Options {
            mesh_as_compute,
            ..Options::default()
        };
        let cs = victory_shader::emit::emit_with(&c, &native, &p, &st, &io, &res, options).unwrap();
        (container, cs)
    }

    fn view(kind: D3D12_ROOT_PARAMETER_TYPE, register: u32, visibility: D3D12_SHADER_VISIBILITY) -> D3D12_ROOT_PARAMETER1 {
        D3D12_ROOT_PARAMETER1 {
            ParameterType: kind,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                    ShaderRegister: register,
                    RegisterSpace: MESH_SPACE,
                    Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
                },
            },
            ShaderVisibility: visibility,
        }
    }

    fn code(bytes: &[u8]) -> D3D12_SHADER_BYTECODE {
        D3D12_SHADER_BYTECODE {
            pShaderBytecode: bytes.as_ptr().cast(),
            BytecodeLength: bytes.len(),
        }
    }

    /// The two passes' root signatures and pipelines, and the layout.
    struct Passes {
        compute: (ID3D12RootSignature, ID3D12PipelineState),
        draw: (ID3D12RootSignature, ID3D12PipelineState),
        layout: Layout,
    }

    fn passes(host: &Host) -> Passes {
        let (container, cs) = program(true);
        assert_eq!(cs.user_data_dwords(), 0, "the program reads no user data");
        let vs = victory_shader::emit::mesh_vertex_shader(&container).unwrap();
        let ps = victory_shader::emit::flat_pixel_shader(&[0]);
        let all = D3D12_SHADER_VISIBILITY_ALL;
        let compute_params = [
            view(D3D12_ROOT_PARAMETER_TYPE_UAV, 0, all),
            view(D3D12_ROOT_PARAMETER_TYPE_UAV, 1, all),
            view(D3D12_ROOT_PARAMETER_TYPE_SRV, 1, all),
        ];
        let (croot, _) = crate::pipeline::host::root_signature(&host.device, &compute_params, &[], true).unwrap();
        let draw_params = [view(D3D12_ROOT_PARAMETER_TYPE_SRV, 0, D3D12_SHADER_VISIBILITY_VERTEX)];
        let (droot, _) = crate::pipeline::host::root_signature(&host.device, &draw_params, &[], false).unwrap();
        // SAFETY: descriptions pointing at live shaders and roots.
        unsafe {
            let cpso = host
                .device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&croot),
                    CS: code(&cs.dxil),
                    ..Default::default()
                })
                .unwrap();
            let mut blend = D3D12_BLEND_DESC::default();
            blend.RenderTarget[0].RenderTargetWriteMask = 0xF;
            let mut formats = [DXGI_FORMAT_UNKNOWN; 8];
            formats[0] = DXGI_FORMAT_R32G32B32A32_FLOAT;
            let dpso = host
                .device
                .CreateGraphicsPipelineState(&D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&droot),
                    VS: code(&vs.shader.dxil),
                    PS: code(&ps),
                    BlendState: blend,
                    SampleMask: u32::MAX,
                    RasterizerState: D3D12_RASTERIZER_DESC {
                        FillMode: D3D12_FILL_MODE_SOLID,
                        CullMode: D3D12_CULL_MODE_NONE,
                        DepthClipEnable: false.into(),
                        ..Default::default()
                    },
                    PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                    NumRenderTargets: 1,
                    RTVFormats: formats,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    ..Default::default()
                })
                .unwrap();
            Passes {
                compute: (croot, cpso),
                draw: (droot, dpso),
                layout: Layout {
                    stride: vs.stride,
                    max_vertices: LANES,
                    max_primitives: LANES,
                    compute: [0, 1, 2],
                    draw: 0,
                },
            }
        }
    }

    /// A cleared SIZE x SIZE float target, its view, and a list recording
    /// into it.
    fn target(host: &Host) -> (ID3D12Resource, ID3D12DescriptorHeap, HostList) {
        // SAFETY: plain creations; the clear names our own view.
        unsafe {
            let heap: ID3D12DescriptorHeap = host
                .device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                    NumDescriptors: 1,
                    ..Default::default()
                })
                .unwrap();
            let mut made: Option<ID3D12Resource> = None;
            host.device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_DEFAULT,
                        ..Default::default()
                    },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                        Width: u64::from(SIZE),
                        Height: SIZE,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                        ..Default::default()
                    },
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    None,
                    &mut made,
                )
                .unwrap();
            let rt = made.unwrap();
            let rtv = heap.GetCPUDescriptorHandleForHeapStart();
            host.device.CreateRenderTargetView(&rt, None, rtv);
            let list = host.new_list().unwrap();
            list.list.ClearRenderTargetView(rtv, &[0.0; 4], None);
            (rt, heap, list)
        }
    }

    /// Binds a pass as `pipeline::host`'s would be (target, viewport).
    fn binder<'a>(list: &'a HostList, p: &'a Passes, heap: &'a ID3D12DescriptorHeap) -> impl FnMut(bool) -> bool + 'a {
        move |compute| {
            let l = &list.list;
            // SAFETY: an open list; live roots, pipelines and view.
            unsafe {
                if compute {
                    l.SetComputeRootSignature(&p.compute.0);
                    l.SetPipelineState(&p.compute.1);
                } else {
                    l.SetGraphicsRootSignature(&p.draw.0);
                    l.SetPipelineState(&p.draw.1);
                    let rtv = heap.GetCPUDescriptorHandleForHeapStart();
                    l.OMSetRenderTargets(1, Some(&rtv), false, None);
                    l.RSSetViewports(&[D3D12_VIEWPORT {
                        Width: SIZE as f32,
                        Height: SIZE as f32,
                        MaxDepth: 1.0,
                        ..Default::default()
                    }]);
                    l.RSSetScissorRects(&[windows::Win32::Foundation::RECT {
                        right: SIZE as i32,
                        bottom: SIZE as i32,
                        ..Default::default()
                    }]);
                }
            }
            true
        }
    }

    /// Copies, at the end of `list`, the target and `bytes` of `buffer`
    /// from `offset` into CPU memory; runs the list; returns the texels
    /// (flat colour or not) and the buffer's dwords.
    fn finish(host: &Host, list: HostList, rt: &ID3D12Resource, (buffer, offset, bytes): (&ID3D12Resource, u64, u64)) -> (Vec<bool>, Vec<u32>) {
        let pitch = u64::from(SIZE) * 16;
        let texels = pitch * u64::from(SIZE);
        let (out, data) = host.shared_buffer(texels + bytes).unwrap();
        // SAFETY: an open list; live resources; the memory is read after
        // the list has run.
        unsafe {
            let l = &list.list;
            l.ResourceBarrier(&[crate::host::transition(
                rt,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            l.CopyTextureRegion(
                &D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&out),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                                Width: SIZE,
                                Height: SIZE,
                                Depth: 1,
                                RowPitch: pitch as u32,
                            },
                        },
                    },
                },
                0,
                0,
                0,
                &D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(rt),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                },
                None,
            );
            l.CopyBufferRegion(&out, texels, buffer, offset, bytes);
            list.close();
            host.execute(&[&list]);
            let f = data.cast::<f32>();
            let lit = (0..(SIZE * SIZE) as usize)
                .map(|t| (0..4).all(|c| f.add(t * 4 + c).read_volatile() == victory_shader::emit::FLAT_COLOUR[c]))
                .collect();
            let words = data.add(texels as usize).cast::<u32>();
            (lit, (0..(bytes / 4) as usize).map(|i| words.add(i).read_volatile()).collect())
        }
    }

    /// A direct dispatch of three groups in chunks of two: every texel is
    /// drawn, and the last chunk (the title's group 2, the scratch's
    /// group 0) holds group number 2 as z.
    #[test]
    fn direct_mesh_dispatch_runs_in_chunks() {
        let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let scratch = scratch().expect("mesh scratch");
        let p = passes(host);
        let (rt, heap, list) = target(host);
        assert!(run_direct(&list, scratch, &p.layout, (3, 2), binder(&list, &p, &heap)));
        let bytes = u64::from(LANES * p.layout.stride);
        let (lit, vertices) = finish(host, list, &rt, (&scratch.buffer, 0, bytes));
        assert!(lit.iter().all(|&l| l), "{} of 256 texels drawn", lit.iter().filter(|&&l| l).count());
        for v in 0..LANES as usize {
            let z = f32::from_bits(vertices[v * 4 + 2]);
            assert_eq!(z, (2 * LANES) as f32, "vertex {v}");
        }
        eprintln!("direct emulated mesh dispatch drew ({})", host.caps.adapter.name);
    }

    /// Indirect: records of 2, 0 and 1 groups and one past the count
    /// become dispatch and draw records, the groups packed in the scratch
    /// in order; every texel is drawn.
    #[test]
    fn indirect_mesh_dispatch_converts_and_draws() {
        let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let scratch = scratch().expect("mesh scratch");
        let p = passes(host);
        let device = &host.device;
        let signatures = signatures(device, (&p.compute.0, p.layout.compute), (&p.draw.0, p.layout.draw)).unwrap();
        let (args, data) = host.shared_buffer(64).unwrap();
        let records = [[2u32, 1, 1], [0, 1, 1], [1, 1, 1], [5, 1, 1]];
        // SAFETY: our mapped buffer, written before the list runs.
        unsafe {
            let words = data.cast::<u32>();
            for (i, w) in records.iter().flatten().enumerate() {
                words.add(i).write_volatile(*w);
            }
            words.add(12).write_volatile(3);
        }
        let (rt, heap, list) = target(host);
        // SAFETY: a live buffer.
        let gpu = unsafe { args.GetGPUVirtualAddress() };
        assert_eq!(
            run_indirect(
                &list,
                scratch,
                &p.layout,
                (&signatures.0, &signatures.1),
                (gpu, Some(gpu + 48)),
                (12, 4),
                binder(&list, &p, &heap),
            ),
            Ok(())
        );
        let (lit, commands) = finish(host, list, &rt, (&scratch.commands, 0, u64::from(DRAWS_AT + 4 * DRAW_RECORD)));
        assert!(lit.iter().all(|&l| l), "{} of 256 texels drawn", lit.iter().filter(|&&l| l).count());
        // SAFETY: a live buffer.
        let base = unsafe { scratch.buffer.GetGPUVirtualAddress() };
        let group = u64::from(LANES * p.layout.stride + LANES * 12);
        let address = |at: usize| u64::from(commands[at]) | u64::from(commands[at + 1]) << 32;
        for (r, (groups, first)) in [(2, 0), (0, 2), (1, 2), (0, 3)].into_iter().enumerate() {
            let at = r * DISPATCH_RECORD as usize / 4;
            assert_eq!(address(at), base + first * group, "record {r}: vertices");
            assert_eq!(commands[at + 6], groups, "record {r}: groups");
            let at = (DRAWS_AT + r as u32 * DRAW_RECORD) as usize / 4;
            assert_eq!(address(at), base + first * group, "record {r}: drawn vertices");
            assert_eq!(commands[at + 6], groups * LANES * 3, "record {r}: indices");
        }
        // A record whose groups do not fit in what the scratch has left
        // runs empty and is counted. (No record alone is past the scratch:
        // it holds as many groups as the bound lets one record have.)
        // SAFETY: our mapped dword and buffer; the list has run before they
        // are read.
        let before = unsafe { (scratch.lost.1 as *const u32).read_volatile() };
        let capacity = groups_per_chunk(p.layout.stride, LANES, LANES);
        // SAFETY: our mapped buffer, written before the list runs.
        unsafe {
            data.cast::<u32>().write_volatile(capacity);
            data.cast::<u32>().add(3).write_volatile(2);
        }
        let (rt, heap, list) = target(host);
        assert!(run_indirect(
            &list,
            scratch,
            &p.layout,
            (&signatures.0, &signatures.1),
            (gpu, None),
            (12, 2),
            binder(&list, &p, &heap),
        )
        .is_ok());
        let (_, commands) = finish(host, list, &rt, (&scratch.commands, 0, u64::from(2 * DISPATCH_RECORD)));
        assert_eq!(commands[6], capacity, "the record that fills the scratch runs");
        assert_eq!(commands[DISPATCH_RECORD as usize / 4 + 6], 0, "a record past the scratch ran");
        // SAFETY: as above.
        let after = unsafe { (scratch.lost.1 as *const u32).read_volatile() };
        assert_eq!(after - before, 2, "groups counted as lost");
        eprintln!("indirect emulated mesh dispatches drew ({})", host.caps.adapter.name);
    }

    /// A batch of three indirect calls: each takes the record slots after
    /// the one before; the first's groups take the scratch from its start,
    /// the others' (converted at once, in any order) the rest, without
    /// overlapping; every texel is drawn.
    #[test]
    fn indirect_mesh_batch_takes_scratch_and_slots_in_turn() {
        let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let scratch = scratch().expect("mesh scratch");
        let p = passes(host);
        let signatures = signatures(&host.device, (&p.compute.0, p.layout.compute), (&p.draw.0, p.layout.draw)).unwrap();
        let (args, data) = host.shared_buffer(64).unwrap();
        // First call: 1 and 2 groups; second: 1 group.
        let records = [[1u32, 1, 1], [2, 1, 1], [1, 1, 1]];
        // SAFETY: our mapped buffer, written before the list runs.
        unsafe {
            let words = data.cast::<u32>();
            for (i, w) in records.iter().flatten().enumerate() {
                words.add(i).write_volatile(*w);
            }
        }
        let (rt, heap, list) = target(host);
        // SAFETY: a live buffer.
        let gpu = unsafe { args.GetGPUVirtualAddress() };
        let call = |at: u64, n: u32| Indirect { layout: &p.layout, signatures: (&signatures.0, &signatures.1), args: (gpu + at, None), records: (12, n) };
        let results = {
            let mut bind = binder(&list, &p, &heap);
            run_batch(&list, scratch, &[call(0, 2), call(24, 1), call(0, 1)], |_, compute| bind(compute))
        };
        assert_eq!(results, vec![Ok(()), Ok(()), Ok(())]);
        let (lit, commands) = finish(host, list, &rt, (&scratch.commands, 0, u64::from(DRAWS_AT + 4 * DRAW_RECORD)));
        assert!(lit.iter().all(|&l| l), "{} of 256 texels drawn", lit.iter().filter(|&&l| l).count());
        // SAFETY: a live buffer.
        let base = unsafe { scratch.buffer.GetGPUVirtualAddress() };
        let group = u64::from(LANES * p.layout.stride + LANES * 12);
        let address = |at: usize| u64::from(commands[at]) | u64::from(commands[at + 1]) << 32;
        for (r, (groups, first)) in [(1, 0), (2, 1)].into_iter().enumerate() {
            let at = r * DISPATCH_RECORD as usize / 4;
            assert_eq!(address(at), base + first * group, "slot {r}: vertices");
            assert_eq!(commands[at + 6], groups, "slot {r}: groups");
            let at = (DRAWS_AT + r as u32 * DRAW_RECORD) as usize / 4;
            assert_eq!(address(at), base + first * group, "slot {r}: drawn vertices");
        }
        // The second and third calls' one group each: groups 3 and 4 of
        // the scratch, one each.
        let mut rest: Vec<u64> = (2..4).map(|r| (address(r * DISPATCH_RECORD as usize / 4) - base) / group).collect();
        rest.sort_unstable();
        assert_eq!(rest, [3, 4], "the unordered converters' scratch");
        for r in 2..4 {
            assert_eq!(commands[r * DISPATCH_RECORD as usize / 4 + 6], 1, "slot {r}: groups");
        }
    }

    /// The converter bounds records as the clamp would: a record of more
    /// than 65,535 groups runs 65,535, and once the list's budget (2^27
    /// threads, 128 a group: 16 such records) is spent the records after
    /// run empty. Past the scratch, a bounded record's groups are counted
    /// as lost and those of a record past the budget are not.
    #[test]
    fn indirect_mesh_records_are_bounded_and_charged() {
        let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let _tables = crate::memory::tests::tables();
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let scratch = scratch().expect("mesh scratch");
        let p = passes(host);
        let signatures = signatures(&host.device, (&p.compute.0, p.layout.compute), (&p.draw.0, p.layout.draw)).unwrap();
        let records = 18u32;
        let (args, data) = host.shared_buffer(u64::from(records) * 12).unwrap();
        // SAFETY: our mapped buffer, written before the list runs.
        unsafe {
            for r in 0..records as usize {
                data.cast::<u32>().add(r * 3).write_volatile(70_000);
            }
        }
        // SAFETY: our mapped dword, read before and after the list runs.
        let before = unsafe { (scratch.lost.1 as *const u32).read_volatile() };
        let (rt, heap, list) = target(host);
        // SAFETY: a live buffer.
        let gpu = unsafe { args.GetGPUVirtualAddress() };
        assert!(run_indirect(
            &list,
            scratch,
            &p.layout,
            (&signatures.0, &signatures.1),
            (gpu, None),
            (12, records),
            binder(&list, &p, &heap),
        )
        .is_ok());
        let (_, commands) = finish(host, list, &rt, (&scratch.commands, 0, u64::from(records * DISPATCH_RECORD)));
        // SAFETY: as above.
        let after = unsafe { (scratch.lost.1 as *const u32).read_volatile() };
        assert_eq!(groups_per_chunk(p.layout.stride, LANES, LANES), 65_535, "the test's scratch holds one bounded record");
        // The first record, bounded, fills the scratch; the next 15 are
        // past it, so lost; the 17th does not fit in the budget's last
        // 2,048 threads, and it and the 18th run empty, not lost.
        assert_eq!(after - before, 15 * 65_535, "groups counted as lost");
        for r in 0..records as usize {
            let groups = if r == 0 { 65_535 } else { 0 };
            assert_eq!(commands[r * DISPATCH_RECORD as usize / 4 + 6], groups, "record {r}: groups");
        }
        // SAFETY: our mapped buffer; the list has run.
        let title = unsafe { data.cast::<u32>().read_volatile() };
        assert_eq!(title, 70_000, "the title's records are read, not written");
    }

    /// Timing, run by hand (`--ignored --nocapture`): what one emulated
    /// mesh call of one group costs on this card through the indirect
    /// signature the emulated path uses (its root views set per record),
    /// against the same program dispatched directly with the views set by
    /// the list. Calls one after another, no barriers between (as in a
    /// batch), then each after a barrier.
    #[test]
    #[ignore]
    fn indirect_root_views_cost() {
        const CALLS: u32 = 512;
        const STAMPS: u32 = 9;
        let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let scratch = scratch().expect("mesh scratch");
        let p = passes(host);
        let device = &host.device;
        let signatures = signatures(device, (&p.compute.0, p.layout.compute), (&p.draw.0, p.layout.draw)).unwrap();
        // The same program on a root with one constant more, set per record.
        let (_, cs) = program(true);
        let all = D3D12_SHADER_VISIBILITY_ALL;
        let constant = D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: MESH_SPACE, Num32BitValues: 1 },
            },
            ShaderVisibility: all,
        };
        let params = [
            view(D3D12_ROOT_PARAMETER_TYPE_UAV, 0, all),
            view(D3D12_ROOT_PARAMETER_TYPE_UAV, 1, all),
            view(D3D12_ROOT_PARAMETER_TYPE_SRV, 1, all),
            constant,
        ];
        let (croot, _) = crate::pipeline::host::root_signature(device, &params, &[], true).unwrap();
        // SAFETY: a description pointing at a live shader and root.
        let cpso: ID3D12PipelineState = unsafe {
            device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&croot),
                    CS: code(&cs.dxil),
                    ..Default::default()
                })
                .unwrap()
        };
        let constant_signature = {
            let mut c = D3D12_INDIRECT_ARGUMENT_DESC { Type: D3D12_INDIRECT_ARGUMENT_TYPE_CONSTANT, ..Default::default() };
            c.Anonymous.Constant = D3D12_INDIRECT_ARGUMENT_DESC_0_1 {
                RootParameterIndex: 3,
                DestOffsetIn32BitValues: 0,
                Num32BitValuesToSet: 1,
            };
            let args = [c, D3D12_INDIRECT_ARGUMENT_DESC { Type: D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH, ..Default::default() }];
            let desc = D3D12_COMMAND_SIGNATURE_DESC {
                ByteStride: 16,
                NumArgumentDescs: 2,
                pArgumentDescs: args.as_ptr(),
                NodeMask: 0,
            };
            let mut out: Option<ID3D12CommandSignature> = None;
            // SAFETY: the description points at live arguments.
            unsafe { device.CreateCommandSignature(&desc, &croot, &mut out).unwrap() };
            out.unwrap()
        };
        // SAFETY: live buffers.
        let (base, bases) = unsafe { (scratch.buffer.GetGPUVirtualAddress(), scratch.bases.GetGPUVirtualAddress()) };
        let views = [base, base + u64::from(LANES * p.layout.stride), bases];
        let (records, data) = host.upload_buffer(u64::from(CALLS * (DISPATCH_RECORD + 16 + DRAW_RECORD))).unwrap();
        // SAFETY: our mapped buffer, written before the list runs.
        unsafe {
            let w = data.cast::<u32>();
            for r in 0..CALLS as usize {
                let at = r * DISPATCH_RECORD as usize / 4;
                for (k, a) in views.into_iter().enumerate() {
                    w.add(at + 2 * k).write_volatile(a as u32);
                    w.add(at + 2 * k + 1).write_volatile((a >> 32) as u32);
                }
                for k in 0..3 {
                    w.add(at + 6 + k).write_volatile(1);
                }
            }
            // Draw records last: the group's vertices and triangles.
            let draws = (CALLS * (DISPATCH_RECORD + 16)) as usize / 4;
            for r in 0..CALLS as usize {
                let at = draws + r * DRAW_RECORD as usize / 4;
                let words = [
                    views[0] as u32,
                    (views[0] >> 32) as u32,
                    views[1] as u32,
                    (views[1] >> 32) as u32,
                    LANES * 12,
                    DXGI_FORMAT_R32_UINT.0 as u32,
                    LANES * 3,
                    1,
                    0,
                    0,
                    0,
                ];
                for (k, v) in words.into_iter().enumerate() {
                    w.add(at + k).write_volatile(v);
                }
            }
            // Constant records after them: the slot, one group.
            let after = (CALLS * DISPATCH_RECORD) as usize / 4;
            for r in 0..CALLS as usize {
                for (k, v) in [r as u32, 1, 1, 1].into_iter().enumerate() {
                    w.add(after + 4 * r + k).write_volatile(v);
                }
            }
        }
        let near = host.default_buffer(u64::from(CALLS * (DISPATCH_RECORD + 16 + DRAW_RECORD))).unwrap();
        let mut heap: Option<ID3D12QueryHeap> = None;
        // SAFETY: plain object creation.
        unsafe {
            device
                .CreateQueryHeap(
                    &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: STAMPS, NodeMask: 0 },
                    &mut heap,
                )
                .unwrap();
        }
        let heap = heap.unwrap();
        let (back, stamps) = host.shared_buffer(u64::from(STAMPS) * 8).unwrap();
        let barrier = crate::indirect::uav_barrier();
        let (_rt, rtv, list) = target(host);
        let l = &list.list;
        let [vertices, triangles, first] = p.layout.compute;
        // SAFETY: an open list; live objects; the stamps are read after the
        // list has run.
        let (ticks, frequency) = unsafe {
            l.CopyBufferRegion(&near, 0, &records, 0, u64::from(CALLS * (DISPATCH_RECORD + 16 + DRAW_RECORD)));
            l.ResourceBarrier(&[crate::host::transition(
                &near,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
            )]);
            l.ResourceBarrier(&[crate::host::transition(
                &scratch.buffer,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            )]);
            l.SetComputeRootSignature(&p.compute.0);
            l.SetPipelineState(&p.compute.1);
            l.EndQuery(&heap, D3D12_QUERY_TYPE_TIMESTAMP, 0);
            let mut stamp = 1;
            for fenced in [false, true] {
                for r in 0..CALLS {
                    if fenced {
                        l.ResourceBarrier(std::slice::from_ref(&barrier));
                    }
                    l.ExecuteIndirect(&signatures.0, 1, &near, u64::from(r * DISPATCH_RECORD), None, 0);
                }
                l.EndQuery(&heap, D3D12_QUERY_TYPE_TIMESTAMP, stamp);
                stamp += 1;
                for _ in 0..CALLS {
                    if fenced {
                        l.ResourceBarrier(std::slice::from_ref(&barrier));
                    }
                    l.SetComputeRootUnorderedAccessView(vertices, views[0]);
                    l.SetComputeRootUnorderedAccessView(triangles, views[1]);
                    l.SetComputeRootShaderResourceView(first, views[2]);
                    l.Dispatch(1, 1, 1);
                }
                l.EndQuery(&heap, D3D12_QUERY_TYPE_TIMESTAMP, stamp);
                stamp += 1;
            }
            l.SetComputeRootSignature(&croot);
            l.SetPipelineState(&cpso);
            l.SetComputeRootUnorderedAccessView(vertices, views[0]);
            l.SetComputeRootUnorderedAccessView(triangles, views[1]);
            l.SetComputeRootShaderResourceView(first, views[2]);
            for fenced in [false, true] {
                for r in 0..CALLS {
                    if fenced {
                        l.ResourceBarrier(std::slice::from_ref(&barrier));
                    }
                    l.ExecuteIndirect(&constant_signature, 1, &near, u64::from(CALLS * DISPATCH_RECORD + 16 * r), None, 0);
                }
                l.EndQuery(&heap, D3D12_QUERY_TYPE_TIMESTAMP, stamp);
                stamp += 1;
            }
            // Draws of what the last call wrote.
            l.ResourceBarrier(&[crate::host::transition(&scratch.buffer, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, READ)]);
            let mut bind = binder(&list, &p, &rtv);
            bind(false);
            l.IASetPrimitiveTopology(windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            let draws_at = u64::from(CALLS * (DISPATCH_RECORD + 16));
            for r in 0..CALLS {
                l.ExecuteIndirect(&signatures.1, 1, &near, draws_at + u64::from(r * DRAW_RECORD), None, 0);
            }
            l.EndQuery(&heap, D3D12_QUERY_TYPE_TIMESTAMP, stamp);
            stamp += 1;
            let ibv = D3D12_INDEX_BUFFER_VIEW { BufferLocation: views[1], SizeInBytes: LANES * 12, Format: DXGI_FORMAT_R32_UINT };
            for _ in 0..CALLS {
                l.SetGraphicsRootShaderResourceView(p.layout.draw, views[0]);
                l.IASetIndexBuffer(Some(&ibv));
                l.DrawIndexedInstanced(LANES * 3, 1, 0, 0, 0);
            }
            l.EndQuery(&heap, D3D12_QUERY_TYPE_TIMESTAMP, stamp);
            l.ResourceBarrier(&[crate::host::transition(&scratch.buffer, READ, D3D12_RESOURCE_STATE_COMMON)]);
            l.ResolveQueryData(&heap, D3D12_QUERY_TYPE_TIMESTAMP, 0, STAMPS, &back, 0);
            list.close();
            host.execute(&[&list]);
            let t: Vec<u64> = (0..STAMPS as usize).map(|i| stamps.cast::<u64>().add(i).read_volatile()).collect();
            (t, host.queue.GetTimestampFrequency().unwrap() as f64)
        };
        let us = |i: usize| (ticks[i + 1] - ticks[i]) as f64 / frequency * 1e6 / f64::from(CALLS);
        eprintln!(
            "one-group mesh call, us each ({}): together: indirect {:.2}, direct {:.2}, indirect with a constant {:.2}; after a barrier: indirect {:.2}, direct {:.2}, indirect with a constant {:.2}; draws: indirect {:.2}, direct {:.2}",
            host.caps.adapter.name,
            us(0),
            us(1),
            us(4),
            us(2),
            us(3),
            us(5),
            us(6),
            us(7)
        );
    }
}
