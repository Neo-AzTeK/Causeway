//! Detiling on the host GPU (`crate::texture`): the tiled bytes go
//! unchanged into an upload buffer, a compute shader gathers them into
//! linear rows in a buffer in video memory, and that buffer is copied into
//! the texture. Both buffers are the list's until it is reset, then go back
//! to a pool. Only the subresources whose tiled bytes may have changed are
//! converted.
//!
//! The shader does no tiling arithmetic: `victory_formats` gives, for each
//! subresource, a table of row and column offsets
//! (`Layout::tables`), which follow the tiled bytes in the upload buffer.
//!
//! Only root descriptors: no descriptor heap. Recorded only into the
//! runtime's own lists, so no title list's bound state changes.
//!
//! shortcut: elements under 4 bytes (the shader moves whole dwords) are
//! detiled on the CPU, and so is everything if the shader is not made.

use std::sync::Mutex;

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::s;

use crate::host::{HostList, host};
use crate::object::This;

const SOURCE: &str = r#"
#define SIGNATURE "RootConstants(num32BitConstants=8, b0), SRV(t0), UAV(u0)"
cbuffer Parameters : register(b0) {
    uint RowDwords;
    uint Height;
    uint ElementDwords;
    uint Out;
    uint Pitch;
    uint SlicePitch;
    uint Columns;
    uint Rows;
};
ByteAddressBuffer Tiled : register(t0);
RWByteAddressBuffer Linear : register(u0);

[RootSignature(SIGNATURE)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= RowDwords) return;
    uint column = Tiled.Load(Columns + (id.x / ElementDwords) * 4);
    uint row = Tiled.Load(Rows + (id.z * Height + id.y) * 4);
    Linear.Store(Out + id.z * SlicePitch + id.y * Pitch + id.x * 4,
        Tiled.Load(row + column + (id.x % ElementDwords) * 4));
}
"#;

struct Subresource {
    constants: [u32; 8],
    groups: [u32; 3],
    /// The tiled bytes it reads lie in this range (others may too).
    span: (usize, usize),
}

/// Buffers kept for the next conversion, up to this many bytes of each kind.
const IDLE: u64 = 256 << 20;
/// Larger buffers are made for one use.
const POOLED: u64 = 64 << 20;

struct Buffer {
    resource: ID3D12Resource,
    /// The mapping of an upload buffer; 0 for one in video memory.
    data: usize,
    size: u64,
}

// SAFETY: D3D12 objects are free-threaded; one list uses a buffer at a time.
unsafe impl Send for Buffer {}

/// Idle buffers: in video memory, and upload.
static POOL: Mutex<[Vec<Buffer>; 2]> = Mutex::new([Vec::new(), Vec::new()]);

/// A buffer a list holds; back to the pool when the list is reset.
pub(crate) struct Pooled(Option<Buffer>);

/// Of [`Plan::record`] (diagnostics): calls, buffers made (not from the
/// pool), microseconds making them, microseconds getting both buffers,
/// microseconds filling the upload one, microseconds in all.
#[cfg(feature = "diagnostics")]
static RECORDS: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// [`RECORDS`] since the last call, times in ms.
#[cfg(feature = "diagnostics")]
pub(crate) fn take_records() -> [f64; 6] {
    let mut out = [0.0; 6];
    for (i, o) in out.iter_mut().enumerate() {
        let v = RECORDS[i].swap(0, std::sync::atomic::Ordering::Relaxed) as f64;
        *o = if i >= 2 { v / 1e3 } else { v };
    }
    out
}

#[cfg(feature = "diagnostics")]
fn note_record(i: usize, v: u64) {
    RECORDS[i].fetch_add(v, std::sync::atomic::Ordering::Relaxed);
}

/// Counts one [`Plan::record`] call and its time when dropped.
#[cfg(feature = "diagnostics")]
struct Recording(std::time::Instant);

#[cfg(feature = "diagnostics")]
impl Drop for Recording {
    fn drop(&mut self) {
        note_record(0, 1);
        note_record(5, self.0.elapsed().as_micros() as u64);
    }
}

impl Pooled {
    fn get(host: &crate::host::Host, size: u64, upload: bool) -> Option<Pooled> {
        let size = if size > POOLED {
            size
        } else {
            size.max(1 << 16).next_power_of_two()
        };
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        let idle = &mut pool[usize::from(upload)];
        if let Some(i) = idle.iter().position(|b| b.size == size) {
            return Some(Pooled(Some(idle.swap_remove(i))));
        }
        drop(pool);
        #[cfg(feature = "diagnostics")]
        let making = std::time::Instant::now();
        let made = if upload {
            let (resource, data) = host.upload_buffer(size)?;
            (resource, data as usize)
        } else {
            (host.unordered_buffer(size)?, 0)
        };
        #[cfg(feature = "diagnostics")]
        {
            note_record(1, 1);
            note_record(2, making.elapsed().as_micros() as u64);
        }
        let (resource, data) = made;
        Some(Pooled(Some(Buffer {
            resource,
            data,
            size,
        })))
    }

    fn buffer(&self) -> &Buffer {
        self.0.as_ref().expect("held until dropped")
    }
}

impl Drop for Pooled {
    fn drop(&mut self) {
        let Some(buffer) = self.0.take() else {
            return;
        };
        if buffer.size > POOLED {
            return;
        }
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        let idle = &mut pool[usize::from(buffer.data != 0)];
        if idle.iter().map(|b| b.size).sum::<u64>() + buffer.size <= IDLE {
            idle.push(buffer);
        }
    }
}

/// What a texture's conversion needs, computed once.
pub(crate) struct Plan {
    /// Bytes of tiled memory; the tables follow them.
    tiled: usize,
    tables: Vec<u32>,
    subresources: Vec<Subresource>,
    /// Bytes of the linear buffer.
    linear: u64,
}

impl Plan {
    /// None: this texture is detiled on the CPU.
    pub(crate) fn new(
        layout: &victory_formats::texture::Layout,
        footprints: &[D3D12_PLACED_SUBRESOURCE_FOOTPRINT],
        rows: &[u32],
        mips: u32,
        linear: u64,
    ) -> Option<Plan> {
        let element = layout.desc.element_bytes;
        if element < 4 || !element.is_multiple_of(4) {
            return None;
        }
        converter()?;
        let tiled = usize::try_from(layout.size).ok()?.next_multiple_of(4);
        let mut tables = Vec::new();
        let mut subresources = Vec::with_capacity(footprints.len());
        for (i, (footprint, &host_rows)) in footprints.iter().zip(rows).enumerate() {
            let (mip, slice) = (i as u32 % mips, i as u32 / mips);
            let t = layout.tables(mip, slice).ok()?;
            let f = footprint.Footprint;
            let row_bytes = u64::from(t.width) * u64::from(element);
            let slice_pitch = u64::from(f.RowPitch) * u64::from(host_rows);
            let end = footprint.Offset
                + u64::from(t.depth - 1) * slice_pitch
                + u64::from(t.height - 1) * u64::from(f.RowPitch)
                + row_bytes;
            if t.height > host_rows || row_bytes > u64::from(f.RowPitch) || end > linear {
                return None;
            }
            let low = |v: &[u32]| v.iter().copied().min().unwrap_or(0) as usize;
            let high = |v: &[u32]| v.iter().copied().max().unwrap_or(0) as usize;
            let span = (
                low(&t.rows) + low(&t.columns),
                (high(&t.rows) + high(&t.columns) + element as usize).min(layout.size as usize),
            );
            let columns = u32::try_from(tiled + tables.len() * 4).ok()?;
            tables.extend_from_slice(&t.columns);
            let row_table = u32::try_from(tiled + tables.len() * 4).ok()?;
            tables.extend_from_slice(&t.rows);
            let dwords = t.width * (element / 4);
            subresources.push(Subresource {
                constants: [
                    dwords,
                    t.height,
                    element / 4,
                    u32::try_from(footprint.Offset).ok()?,
                    f.RowPitch,
                    u32::try_from(slice_pitch).ok()?,
                    columns,
                    row_table,
                ],
                groups: [dwords.div_ceil(64), t.height, t.depth],
                span,
            });
        }
        Some(Plan {
            tiled,
            tables,
            subresources,
            linear,
        })
    }

    /// Records the conversion into `list`, one of the runtime's own, and
    /// the copy into `texture` (the host copy of `resource`), which is left
    /// in the copy destination state. Only what reads from the `dirty` byte
    /// ranges of the tiled memory (none: all of it). `fill(to, ranges)`
    /// writes those ranges of the tiled bytes at their offsets from `to`.
    /// False if the host gave no buffers.
    /// Copies `bytes`, the texture's host bytes in `footprints`' layout (a
    /// `crate::store` entry), into `texture` through a pooled upload
    /// buffer the list keeps until it is reset: no conversion. False if no
    /// buffer is had.
    pub(crate) fn upload_linear(
        list: &HostList,
        resource: This,
        texture: &ID3D12Resource,
        footprints: &[D3D12_PLACED_SUBRESOURCE_FOOTPRINT],
        bytes: &[u8],
    ) -> bool {
        const COPY_DEST: u32 = 0x400;
        let Some(from) = host().and_then(|host| Pooled::get(host, bytes.len() as u64, true)) else {
            return false;
        };
        let buffer = from.buffer().resource.clone();
        // SAFETY: a mapped upload buffer at least `bytes.len()` long, the
        // list's alone until it is reset.
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                from.buffer().data as *mut u8,
                bytes.len(),
            )
        };
        list.keep_pooled(from);
        crate::list::ensure_state(list, resource, COPY_DEST);
        for (i, footprint) in footprints.iter().enumerate() {
            crate::texture::copy_region(list, texture, &buffer, i, footprint);
        }
        true
    }

    // The list, the texture (title and host), its layout, what changed, the
    // queue to record on and the reader: one record each, passed as given.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record(
        &self,
        list: &HostList,
        resource: This,
        texture: &ID3D12Resource,
        footprints: &[D3D12_PLACED_SUBRESOURCE_FOOTPRINT],
        dirty: Option<&[(usize, usize)]>,
        on: Option<&ID3D12GraphicsCommandList>,
        fill: impl FnOnce(*mut u8, &[(usize, usize)]),
    ) -> bool {
        const COMMON: u32 = 0;
        const COPY_DEST: u32 = 0x400;
        #[cfg(feature = "diagnostics")]
        let _recording = Recording(std::time::Instant::now());
        let (Some(host), Some(converter)) = (host(), converter()) else {
            return false;
        };
        let chosen: Vec<usize> = (0..self.subresources.len())
            .filter(|&i| {
                let (a, b) = self.subresources[i].span;
                dirty.is_none_or(|d| d.iter().any(|&(from, to)| from < b && a < to))
            })
            .collect();
        if chosen.is_empty() {
            crate::list::ensure_state(list, resource, if on.is_some() { COMMON } else { COPY_DEST });
            return true;
        }
        // The ranges to read: the chosen spans, merged.
        let mut ranges: Vec<(usize, usize)> =
            chosen.iter().map(|&i| self.subresources[i].span).collect();
        ranges.sort_unstable();
        ranges.dedup_by(|next, kept| {
            let joined = next.0 <= kept.1;
            if joined {
                kept.1 = kept.1.max(next.1);
            }
            joined
        });
        let size = (self.tiled + self.tables.len() * 4) as u64;
        #[cfg(feature = "diagnostics")]
        let getting = std::time::Instant::now();
        let (Some(from), Some(to)) = (
            Pooled::get(host, size, true),
            Pooled::get(host, self.linear, false),
        ) else {
            return false;
        };
        let input = from.buffer().resource.clone();
        let data = from.buffer().data as *mut u8;
        let output = to.buffer().resource.clone();
        list.keep_pooled(from);
        list.keep_pooled(to);
        #[cfg(feature = "diagnostics")]
        let filling = std::time::Instant::now();
        #[cfg(feature = "diagnostics")]
        note_record(3, filling.duration_since(getting).as_micros() as u64);
        fill(data, &ranges);
        #[cfg(feature = "diagnostics")]
        note_record(4, filling.elapsed().as_micros() as u64);
        // SAFETY: the upload buffer holds the tables after the tiled bytes,
        // at a multiple of 4.
        unsafe {
            std::ptr::copy_nonoverlapping(
                self.tables.as_ptr(),
                data.add(self.tiled).cast::<u32>(),
                self.tables.len(),
            );
        }
        // On a compute queue of ours (`crate::copyqueue`): the upload list's
        // prelude leaves the texture common, and it is common again after.
        let l = on.unwrap_or(&list.list);
        // SAFETY: an open list of the runtime's; live buffers, kept by the
        // list; the constants and dispatches stay inside them (`new`).
        unsafe {
            l.SetComputeRootSignature(&converter.root);
            l.SetPipelineState(&converter.pso);
            l.SetComputeRootShaderResourceView(1, input.GetGPUVirtualAddress());
            l.SetComputeRootUnorderedAccessView(2, output.GetGPUVirtualAddress());
            for &i in &chosen {
                let s = &self.subresources[i];
                l.SetComputeRoot32BitConstants(0, 8, s.constants.as_ptr().cast(), 0);
                let [x, y, z] = s.groups;
                l.Dispatch(x, y, z);
            }
            l.ResourceBarrier(&[crate::host::transition(
                &output,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
        }
        if on.is_some() {
            crate::list::ensure_state(list, resource, COMMON);
            // SAFETY: an open list; a live texture, common at this point.
            unsafe {
                l.ResourceBarrier(&[crate::host::transition(
                    texture,
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )])
            };
        } else {
            crate::list::ensure_state(list, resource, COPY_DEST);
        }
        for &i in &chosen {
            let footprint = &footprints[i];
            let to = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: a borrowed pointer the location never releases.
                pResource: unsafe { std::mem::transmute_copy(texture) },
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    SubresourceIndex: i as u32,
                },
            };
            let from = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: as above.
                pResource: unsafe { std::mem::transmute_copy(&output) },
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: *footprint,
                },
            };
            // SAFETY: an open list; both locations name live resources.
            unsafe { l.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
        }
        if on.is_some() {
            // SAFETY: as above.
            unsafe {
                l.ResourceBarrier(&[crate::host::transition(
                    texture,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_COMMON,
                )])
            };
        }
        true
    }
}

struct Converter {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Converter {}
// SAFETY: as above.
unsafe impl Sync for Converter {}

fn converter() -> Option<&'static Converter> {
    static MADE: std::sync::OnceLock<Option<Converter>> = std::sync::OnceLock::new();
    MADE.get_or_init(|| match compile() {
        Ok(c) => Some(c),
        Err(e) => {
            tracing::warn!(error = %e, "textures are detiled on the CPU: no detiling shader");
            None
        }
    })
    .as_ref()
}

fn compile() -> windows::core::Result<Converter> {
    let device = &host().ok_or_else(windows::core::Error::empty)?.device;
    let (root, pso) = crate::rootsig::compute_pipeline(device, SOURCE, s!("detile"), 0, "detiling shader")?;
    crate::host::name(&pso, || NAME.into());
    Ok(Converter { root, pso })
}

/// The detiling pipeline's name in a frame capture (`crate::replay`).
pub(crate) const NAME: &str = "victory: detiling";

/// The detiling shader's code, as its pipeline is made from it: a capture
/// made before pipelines were named knows it by these bytes.
#[cfg(feature = "diagnostics")]
pub(crate) fn code() -> Option<Vec<u8>> {
    crate::rootsig::compile_compute(SOURCE, s!("detile"), 0, "detiling shader").ok()
}

/// Of one dispatch of the detiling shader: what it reads or writes outside
/// its buffers (the shader checks nothing, so any of these hangs or faults
/// the card), and table words that could not be checked.
#[cfg(any(test, feature = "diagnostics"))]
#[derive(Debug, Default)]
pub(crate) struct Reach {
    pub(crate) outside: Vec<String>,
    pub(crate) unknown: Vec<String>,
}

/// [`Reach`] of one dispatch: `constants` and `groups` as dispatched,
/// `input` and `output` the bytes its two root views reach (from their
/// address to their buffer's end), `word(at)` the input's dword at byte `at`
/// (None: not known).
#[cfg(any(test, feature = "diagnostics"))]
pub(crate) fn outside(
    constants: &[u32; 8],
    groups: [u32; 3],
    input: u64,
    output: u64,
    mut word: impl FnMut(u64) -> Option<u32>,
) -> Reach {
    let [row_dwords, height, element, out, pitch, slice_pitch, columns, rows] = constants.map(u64::from);
    let [_, gy, gz] = groups.map(u64::from);
    let mut bad = Vec::new();
    if element == 0 {
        bad.push("ElementDwords is 0".into());
        return Reach { outside: bad, unknown: Vec::new() };
    }
    let column_words = row_dwords.div_ceil(element);
    let row_words = gz * gy.min(height);
    for (what, at, n) in [("column table", columns, column_words), ("row table", rows, row_words)] {
        if at + 4 * n > input {
            bad.push(format!("the {what} ({n} words at {at:#x}) runs past the input's end ({input:#x})"));
        }
    }
    if gy > height {
        bad.push(format!("{gy} groups down for {height} rows: rows past the table are read"));
    }
    if row_dwords > 0 && gy > 0 && gz > 0 {
        let end = out + (gz - 1) * slice_pitch + (gy - 1) * pitch + row_dwords * 4;
        if end > output {
            bad.push(format!("writes up to {end:#x}, past the output's end ({output:#x})"));
        }
    }
    if !bad.is_empty() {
        return Reach { outside: bad, unknown: Vec::new() };
    }
    // Every read is row + column + a dword of the element: the largest of
    // each table bounds them all.
    let mut unknown = Vec::new();
    let mut most = |what: &str, at: u64, n: u64, lost: &mut Vec<String>| {
        let mut high: Option<(u64, u32)> = None;
        let mut lost_words = Vec::new();
        for i in 0..n {
            match word(at + 4 * i) {
                Some(w) if high.is_none_or(|h| w > h.1) => high = Some((i, w)),
                Some(_) => {}
                None => lost_words.push(i),
            }
        }
        if !lost_words.is_empty() {
            let first: Vec<String> = lost_words.iter().take(4).map(u64::to_string).collect();
            lost.push(format!(
                "{} of the {n} words of the {what} at {at:#x} are not in the capture (word {})",
                lost_words.len(),
                first.join(", ")
            ));
        }
        high
    };
    let column = most("column table", columns, column_words, &mut unknown);
    let row = most("row table", rows, row_words, &mut unknown);
    if let (Some((ci, c)), Some((ri, r))) = (column, row) {
        let end = u64::from(r) + u64::from(c) + element * 4;
        if end > input {
            bad.push(format!(
                "row word {ri} ({r:#x}) + column word {ci} ({c:#x}) reads up to {end:#x}, past the input's end ({input:#x})"
            ));
        }
    }
    Reach { outside: bad, unknown }
}

#[cfg(test)]
mod tests {
    /// A dispatch whose tables stay inside its input passes; a table word
    /// past the input's end, or one the capture lacks, is named.
    #[test]
    fn a_dispatch_reading_outside_its_input_is_named() {
        // 2 elements of 2 dwords a row, 3 rows, 1 slice; tables after 64 bytes.
        let constants = [4, 3, 2, 0, 16, 48, 64, 72];
        let mut words = std::collections::HashMap::from([(64, 0), (68, 8), (72, 0), (76, 16), (80, 32)]);
        let ok = super::outside(&constants, [1, 3, 1], 84, 48, |at| words.get(&at).copied());
        assert!(ok.outside.is_empty() && ok.unknown.is_empty(), "{ok:?}");
        words.insert(80, 0x4000);
        let far = super::outside(&constants, [1, 3, 1], 84, 48, |at| words.get(&at).copied());
        assert!(far.outside.iter().any(|b| b.contains("row word 2 (0x4000)")), "{far:?}");
        words.remove(&76);
        let lost = super::outside(&constants, [1, 3, 1], 84, 48, |at| words.get(&at).copied());
        assert!(lost.unknown.iter().any(|b| b.contains("1 of the 3 words of the row table") && b.contains("(word 1)")), "{lost:?}");
        let short = super::outside(&constants, [1, 3, 1], 76, 48, |_| Some(0));
        assert!(short.outside.iter().any(|b| b.contains("row table")), "{short:?}");
        let wide = super::outside(&constants, [1, 3, 1], 84, 40, |_| Some(0));
        assert!(wide.outside.iter().any(|b| b.contains("past the output's end")), "{wide:?}");
    }

    /// The detiling shader builds with whichever compiler the host has
    /// (under Wine's, textures were detiled on the CPU).
    #[test]
    fn detiling_shader_builds() {
        if super::host().is_none() {
            return; // no host GPU here
        }
        assert!(super::converter().is_some());
    }
}
