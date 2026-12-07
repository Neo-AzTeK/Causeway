//! Indirect execution's arguments, bounded before the GPU reads them. The
//! title's own compute passes write most of them; a pass we drop or
//! translate wrongly leaves whatever the memory held, and a draw of four
//! billion vertices or a dispatch past the host's limits runs until the
//! host resets the display driver. So every record is clamped on the GPU,
//! just before its execution, by a compute shader of ours (HLSL compiled by
//! the system's compiler; a 5.1 shader with its root signature inside).
//!
//! Each list also has a budget (2^27 vertex instances or threads, groups
//! counted as 64 threads, mesh groups as 128): records past it run empty,
//! so a list of thousands of garbage records cannot run for seconds
//! either.
//!
//! Emulated mesh pipelines' records are bounded by the pass that converts
//! them (`crate::mesh::convert`, by the same rules and budget), which reads
//! them in order anyway: a clamp of its own before it would cost a
//! dispatch, a pipeline change and two drains a call.
//!
//! shortcut: the bounds (2^24 vertices, 2^26 vertex instances, 65,535
//! groups per dimension and 2^20 per dispatch, one-dimensional mesh
//! dispatches, the budget) cut legitimate work beyond them; raise them if
//! the title needs more.

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::s;

use crate::host::{HostList, host, transition};

const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), UAV(u0), UAV(u1)"
// `unbounded`: no list budget (`VICTORY_OFF=budget`, diagnostics).
cbuffer Record : register(b0) { uint kind; uint stride; uint records; uint unbounded; };
// Words, not bytes: Wine's HLSL compiler has no Load on a read-write byte
// address buffer; the host binds both 4-byte aligned (`bound`).
RWStructuredBuffer<uint> args : register(u0);
// The list's work so far (vertex instances, threads): past the budget,
// records run empty.
RWStructuredBuffer<uint> budget : register(u1);
static const uint BUDGET = 1u << 27;
// Groups of one dispatch; more run empty.
static const uint GROUPS = 1u << 20;
uint3 load3(uint at) { return uint3(args[at], args[at + 1], args[at + 2]); }
void store3(uint at, uint3 v) { args[at] = v.x; args[at + 1] = v.y; args[at + 2] = v.z; }
// Clamps the record at word `at` in place; its cost.
uint clamped(uint at) {
    uint cost;
    if (kind <= 1) {
        // Draws: vertex or index count, then instances.
        uint count = min(args[at], 1u << 24);
        uint instances = min(args[at + 1], (1u << 26) / max(count, 1u));
        cost = count * instances;
        args[at] = count;
        args[at + 1] = instances;
    } else if (kind == 2) {
        uint3 g = min(load3(at), uint3(65535, 65535, 65535));
        // x * y fits 32 bits; the whole count may not.
        if (g.z != 0 && g.x * g.y > GROUPS / g.z) {
            g = uint3(0, 0, 0);
        }
        cost = g.x * g.y * g.z * 64;
        store3(at, g);
    } else {
        // Mesh dispatches: the console's are one-dimensional, so the
        // second and third counts mean nothing (a title may store them as
        // 0, which multiplied out would run nothing): run as (x, 1, 1).
        uint3 g = uint3(min(args[at], 65535u), 1u, 1u);
        cost = g.x * 128;
        store3(at, g);
    }
    return cost;
}
// A record past the budget (no cost reaches it).
static const uint PAST = 0xffffffffu;
groupshared uint costs[64];
// One group walks the records in tiles of 64: every lane clamps its own
// record, then the first lane charges the tile's records in order. No
// other group shares the budget: a shared add wraps once enough records
// are rejected, and a compare-exchange retries more the more records fit.
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint lane : SV_GroupIndex) {
    uint left = 0;
    if (lane == 0) {
        left = unbounded != 0 ? BUDGET : BUDGET - min(budget[0], BUDGET);
    }
    for (uint tile = 0; tile < records / 64 + min(records % 64, 1u); tile++) {
        uint record = tile * 64 + lane;
        uint at = record * (stride / 4);
        uint cost = 0;
        if (record < records) {
            cost = clamped(at);
        }
        costs[lane] = cost;
        GroupMemoryBarrierWithGroupSync();
        if (lane == 0) {
            for (uint i = 0; i < 64; i++) {
                if (costs[i] > left) {
                    // The first record that does not fit takes what is
                    // left, so those after it run empty too.
                    costs[i] = PAST;
                    left = 0;
                } else {
                    left -= costs[i];
                }
            }
        }
        GroupMemoryBarrierWithGroupSync();
        if (costs[lane] == PAST) {
            // Draws keep their layout with no vertices; groups become zero.
            args[at] = 0;
        }
    }
    if (lane == 0 && unbounded == 0) {
        budget[0] = BUDGET - left;
    }
}
"#;

struct Clamp {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Clamp {}
// SAFETY: as above.
unsafe impl Sync for Clamp {}

fn clamp() -> Option<&'static Clamp> {
    static CLAMP: std::sync::OnceLock<Option<Clamp>> = std::sync::OnceLock::new();
    CLAMP
        .get_or_init(|| match make() {
            Ok(c) => Some(c),
            Err(e) => {
                tracing::warn!(error = %e, "no argument clamp: indirect execution dropped");
                None
            }
        })
        .as_ref()
}

fn make() -> windows::core::Result<Clamp> {
    let device = &host().ok_or_else(windows::core::Error::empty)?.device;
    let (root, pso) = crate::rootsig::compute_pipeline(device, SOURCE, s!("clamp"), 0, "argument clamp")?;
    // `victory replay --skip-clamps` finds it by this name.
    #[cfg(feature = "diagnostics")]
    crate::host::name(&pso, || crate::replay::play::CLAMP.into());
    Ok(Clamp { root, pso })
}

/// Records, in `list`, the clamp of `records` records of `kind` (PC
/// argument numbering) `stride` bytes apart at host address `gpu` in
/// `buffer`, and leaves the buffer ready to be read as arguments. Replaces
/// the list's compute root signature and pipeline (callers bind theirs
/// after). False if the clamp is not available.
pub(crate) fn bound(
    list: &HostList,
    buffer: &ID3D12Resource,
    gpu: u64,
    (kind, stride, records): (u32, u32, u32),
) -> bool {
    let (Some(c), Some(budget)) = (clamp(), list.budget()) else {
        return false;
    };
    if !gpu.is_multiple_of(4) || !stride.is_multiple_of(4) {
        return false;
    }
    list.gpu_op();
    let l = &list.list;
    let constants = [kind, stride, records, u32::from(!crate::switch::kept("budget"))];
    // SAFETY: an open list; our root signature, pipeline and a live buffer
    // the caller's list holds.
    unsafe {
        // Earlier shader writes (the title's argument passes) first.
        l.ResourceBarrier(&[uav_barrier()]);
        l.SetComputeRootSignature(&c.root);
        l.SetPipelineState(&c.pso);
        l.SetComputeRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
        l.SetComputeRootUnorderedAccessView(1, gpu);
        l.SetComputeRootUnorderedAccessView(2, budget);
        // One group walks every record.
        l.Dispatch(records.min(1), 1, 1);
        l.ResourceBarrier(&[
            uav_barrier(),
            transition(
                buffer,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
            ),
        ]);
    }
    true
}

/// A list's indirect-work budget ([`SOURCE`]'s `BUDGET`).
#[cfg(feature = "diagnostics")]
const BUDGET: u32 = 1 << 27;

/// A list ran having charged `charged` of its budget: a spent one ran its
/// later records empty, so their work is missing from the frame. Counted,
/// and logged the first times and then now and again (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn note_spent(charged: u32) {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static SPENT: AtomicU64 = AtomicU64::new(0);
    if charged < BUDGET {
        return;
    }
    let lists = SPENT.fetch_add(1, Relaxed) + 1;
    if lists <= 8 || lists.is_multiple_of(100) {
        tracing::warn!(
            lists,
            frame = crate::queue::presented() + 1,
            "a list spent its indirect-work budget: its later indirect records ran empty"
        );
    }
}

/// After the execution: the buffer back to unordered access, where the
/// title's passes keep using it.
pub(crate) fn done(list: &HostList, buffer: &ID3D12Resource) {
    list.gpu_op();
    // SAFETY: an open list and a live buffer.
    unsafe {
        list.list.ResourceBarrier(&[transition(
            buffer,
            D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        )])
    };
}

/// A barrier between all unordered-access work before it and after it.
pub(crate) fn uav_barrier() -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: std::mem::ManuallyDrop::new(None) }),
        },
    }
}

/// Of one clamp dispatch: what it would read or write outside its two
/// buffers (the shader checks nothing, so any of these hangs or faults the
/// card). `constants` as dispatched (kind, stride, records, unbounded),
/// `args` and `budget` the bytes its root views reach (from their address
/// to their buffer's end).
#[cfg(any(test, feature = "diagnostics"))]
pub(crate) fn outside(constants: &[u32], args: u64, budget: u64) -> Vec<String> {
    let [stride, records] = [1, 2].map(|i| u64::from(constants.get(i).copied().unwrap_or(0)));
    let mut bad = Vec::new();
    if records > 0 {
        let end = args_reach(constants);
        if end > args {
            bad.push(format!(
                "{records} records {stride} bytes apart reach {end:#x}, past the arguments' end ({args:#x})"
            ));
        }
    }
    if budget < 4 {
        bad.push(format!("the budget word is past its buffer's end ({budget:#x} bytes)"));
    }
    bad
}

/// Of one clamp dispatch (`constants` as dispatched): how many bytes from
/// its arguments view's address it reads and writes.
#[cfg(any(test, feature = "diagnostics"))]
pub(crate) fn args_reach(constants: &[u32]) -> u64 {
    let [kind, stride, records] = [0, 1, 2].map(|i| u64::from(constants.get(i).copied().unwrap_or(0)));
    // Draws clamp two words of a record, dispatches three.
    let words = if kind <= 1 { 2 } else { 3 };
    match records {
        0 => 0,
        _ => ((records - 1) * (stride / 4) + words) * 4,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_clamp_past_its_arguments_is_named() {
        // 10 dispatch records 12 bytes apart: 120 bytes.
        assert!(super::outside(&[2, 12, 10, 0], 120, 4).is_empty());
        assert!(super::outside(&[2, 12, 10, 0], 116, 4)[0].contains("past the arguments' end"));
        // Draws clamp two words: the last record's third and fourth are not touched.
        assert!(super::outside(&[0, 16, 10, 0], 9 * 16 + 8, 4).is_empty());
        assert!(super::outside(&[2, 12, 0, 0], 0, 4).is_empty(), "no records, nothing read");
        assert!(super::outside(&[2, 12, 1, 0], 12, 0)[0].contains("budget"));
    }

    /// The clamp compiles with the system's compiler and the host takes it.
    #[test]
    fn argument_clamp_builds() {
        if super::host().is_none() {
            return; // no host GPU here
        }
        assert!(super::clamp().is_some());
    }

    /// Clamps `records` records of `kind`, filled by repeating `words`,
    /// `calls` times in one list: each record's first word after (zero when
    /// it runs empty). One record more follows them and must stay as
    /// written. `None` without a host GPU.
    fn clamped(kind: u32, words: &[u32], records: u32, calls: u32) -> Option<Vec<u32>> {
        let per = if kind == 0 { 4 } else if kind == 1 { 5 } else { 3 };
        Some(clamped_words(kind, words, records, calls)?.into_iter().step_by(per).collect())
    }

    /// [`clamped`], every word of every record after.
    fn clamped_words(kind: u32, words: &[u32], records: u32, calls: u32) -> Option<Vec<u32>> {
        let host = super::host()?;
        // Words in a record of `kind`.
        let per = match kind {
            0 => 4,
            1 => 5,
            _ => 3,
        };
        let spec = (kind, per as u32 * 4, records);
        let all = per * (records as usize + 1);
        let (buffer, data) = host.shared_buffer(all as u64 * 4).unwrap();
        let data = data.cast::<u32>();
        let list = host.new_list().unwrap();
        // SAFETY: our mapped buffer, written before the list runs and read
        // after it has; a live buffer.
        unsafe {
            for at in 0..all {
                data.add(at).write_volatile(words[at % words.len()]);
            }
            let gpu = buffer.GetGPUVirtualAddress();
            for _ in 0..calls {
                assert!(super::bound(&list, &buffer, gpu, spec));
                super::done(&list, &buffer);
            }
            list.close();
            host.execute(&[&list]);
            for at in all - per..all {
                assert_eq!(data.add(at).read_volatile(), words[at % words.len()]);
            }
            Some((0..all - per).map(|i| data.add(i).read_volatile()).collect())
        }
    }

    /// Rejected records do not wrap the budget: of 128 garbage draws (2^26
    /// vertex instances each once clamped) two run, where a wrapping add
    /// let four; of 600 garbage mesh dispatches 16, not 31.
    #[test]
    fn rejected_records_do_not_wrap_the_budget() {
        let _tables = crate::memory::tests::tables();
        let Some(draws) = clamped(0, &[u32::MAX], 128, 1) else {
            return; // no host GPU here
        };
        assert_eq!(draws.iter().filter(|&&count| count != 0).count(), 2);
        let meshes = clamped(10, &[u32::MAX], 600, 1).unwrap();
        assert_eq!(meshes.iter().filter(|&&groups| groups != 0).count(), 16);
    }

    /// Mesh records run as (x, 1, 1) whatever their other two counts hold:
    /// one stored as (5, 0, 0) runs five groups, not none.
    #[test]
    fn mesh_records_are_one_dimensional() {
        let _tables = crate::memory::tests::tables();
        let Some(meshes) = clamped_words(10, &[5, 0, 0, 7, 3, 9], 2, 1) else {
            return; // no host GPU here
        };
        assert_eq!(meshes, [5, 1, 1, 7, 1, 1]);
    }

    /// The budget goes to the first records, in order: of 200 draws of
    /// 3 * 2^18 vertices the first 170 run (it ends inside the third tile);
    /// small records that all fit all run.
    #[test]
    fn the_budget_goes_to_the_first_records() {
        let _tables = crate::memory::tests::tables();
        let Some(draws) = clamped(0, &[3 << 18, 1, 0, 0], 200, 1) else {
            return; // no host GPU here
        };
        assert!(draws[..170].iter().all(|&count| count != 0));
        assert!(draws[170..].iter().all(|&count| count == 0));
        let small = clamped(0, &[1], 1 << 16, 1).unwrap();
        assert!(small.iter().all(|&count| count == 1));
    }

    /// A record that does not fit ends the budget: after two draws of
    /// 3 * 2^24 vertex instances a third takes what is left, and the small
    /// ones after it run empty.
    #[test]
    fn a_record_that_does_not_fit_ends_the_budget() {
        let _tables = crate::memory::tests::tables();
        let mut words = [1 << 24, 3, 0, 0].repeat(3);
        words.extend([3, 1, 0, 0].repeat(6));
        let Some(draws) = clamped(0, &words, 8, 1) else {
            return; // no host GPU here
        };
        let ran: Vec<bool> = draws.iter().map(|&count| count != 0).collect();
        assert_eq!(ran, [true, true, false, false, false, false, false, false]);
    }

    /// The budget is the list's: a second execution of the same records
    /// finds it spent, and they all run empty.
    #[test]
    fn a_spent_budget_stays_spent() {
        let _tables = crate::memory::tests::tables();
        let Some(twice) = clamped(1, &[u32::MAX], 64, 2) else {
            return; // no host GPU here
        };
        assert!(twice.iter().all(|&count| count == 0));
    }
}
