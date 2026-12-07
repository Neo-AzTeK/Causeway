//! Command allocators and command lists.
//!
//! The title's inlined code writes packets into a list only while its put
//! pointer is below a limit, and calls the list's method otherwise. Our
//! lists keep the pointer and every limit at zero, so every command reaches
//! the table as a call.
//!
//! Each list records onto a host command list as its methods are called;
//! draw state lives in `crate::draw`. Methods not
//! written yet log once with their caller, so a run lists what to do next.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::mem::offset_of;

use crate::object::{
    self, ALLOCATOR, E_INVALIDARG, HRESULT, Iid, LIST, Object, S_OK, Table, This, guid,
};
use crate::queue::Written;
use crate::resource::PAGEABLE_IIDS;

const ALLOCATOR_IIDS: [Iid; 4] = [
    guid(
        0x6102dee4,
        0xaf59,
        0x4b09,
        [0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b, 0x24],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

/// The list interfaces up to `ID3D12GraphicsCommandList6` (the table has
/// all their slots): those whose ids are the same as on PC, the console's
/// own List5 and List6 (the title asks for List6), then the
/// device child's.
const LIST_IIDS: [Iid; 10] = [
    guid(
        0x7116d91c,
        0xe7e4,
        0x47ce,
        [0xb8, 0xc6, 0xec, 0x81, 0x68, 0xf4, 0x37, 0xe5],
    ),
    guid(
        0x5b160d0f,
        0xac1b,
        0x4185,
        [0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55],
    ),
    guid(
        0x553103fb,
        0x1fe7,
        0x4557,
        [0xbb, 0x38, 0x94, 0x6d, 0x7d, 0x0e, 0x7c, 0xa7],
    ),
    guid(
        0x38c3e585,
        0xff17,
        0x412c,
        [0x91, 0x50, 0x4f, 0xc6, 0xf9, 0xd7, 0x2a, 0x28],
    ),
    guid(
        0x6fda83a7,
        0xb84c,
        0x4e38,
        [0x9a, 0xc8, 0xc7, 0xbd, 0x22, 0x01, 0x6b, 0x3d],
    ),
    guid(
        0x8754318e,
        0xd3a9,
        0x4541,
        [0x98, 0xcf, 0x64, 0x5b, 0x50, 0xdc, 0x48, 0x74],
    ),
    guid(
        0x55050859,
        0x4024,
        0x474c,
        [0x98, 0xcf, 0x64, 0x5b, 0x51, 0xdc, 0x48, 0x74],
    ),
    guid(
        0xc3827890,
        0x4024,
        0x474c,
        [0x98, 0xcf, 0x64, 0x5b, 0x51, 0xdc, 0x48, 0x74],
    ),
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
struct Allocator {
    object: Object,
    kind: u32,
}

/// The layout the title's inlined code reads.
#[repr(C)]
struct List {
    object: Object,
    kind: u32,
    /// The put pointer, then the plain, draw, API and unbiased API limits:
    /// all zero, so every inline check fails.
    put: [u64; 5],
    reserved: [u32; 64],
    /// State the inline code keeps for building packets; unused by us.
    graphics_root_headers: [u32; 128],
    compute_root_headers: [u32; 128],
    pipeline_shadow: [u32; 8],
    /// Newer titles' lists are larger: the title's state flush
    /// (title+0x32786) copies a pipeline's 32 bytes to +0x544..+0x564 and
    /// tests +0x548, so its layout runs past 0x560. Its size is unknown;
    /// this keeps our fields clear of whatever the title writes there.
    newer: [u32; 256],
    /// Ours, after the console layout: memory handed out by
    /// [`allocate_upload`], kept until the list is reset; the host list the
    /// calls record into, and the draw state the title set.
    uploads: std::sync::Mutex<Vec<Upload>>,
    #[cfg(windows)]
    host: Option<crate::host::HostList>,
    #[cfg(windows)]
    state: std::sync::Mutex<crate::draw::State>,
}
const _: () = assert!(offset_of!(List, put) == 0x18);
const _: () = assert!(offset_of!(List, pipeline_shadow) + 32 == 0x560);

/// Runs `f` with the host list and draw state of a title list, if there
/// is a host GPU; emulated mesh calls left waiting are recorded first
/// (`crate::draw::State::flush_mesh`).
#[cfg(windows)]
#[track_caller]
pub(crate) fn with_state(this: This, f: impl FnOnce(&crate::host::HostList, &mut crate::draw::State)) {
    with_state_as(this, (false, true), f);
}

/// [`with_state`] for a draw or dispatch (counted apart in diagnostics).
#[track_caller]
pub(crate) fn with_draw_state(this: This, f: impl FnOnce(&crate::host::HostList, &mut crate::draw::State)) {
    with_state_as(this, (true, true), f);
}

/// [`with_state`] for what records nothing into the host list (the title's
/// root arguments, pipeline, heaps, buffers): waiting emulated mesh calls
/// keep waiting, bound later with the state they were made with.
pub(crate) fn with_setter_state(this: This, f: impl FnOnce(&crate::host::HostList, &mut crate::draw::State)) {
    with_state_as(this, (false, false), f);
}

/// [`with_draw_state`] for indirect calls, which record waiting emulated
/// mesh calls themselves unless they are one (`crate::draw::State::execute_indirect`).
fn with_indirect_state(this: This, f: impl FnOnce(&crate::host::HostList, &mut crate::draw::State)) {
    with_state_as(this, (true, false), f);
}

#[track_caller]
fn with_state_as(this: This, (draw, flush): (bool, bool), f: impl FnOnce(&crate::host::HostList, &mut crate::draw::State)) {
    let Some(list) = host_list(this) else { return };
    // SAFETY: the title passes one of our lists.
    let state = unsafe { &(*this.cast::<List>()).state };
    // The title's threads record here: their time is not in the frame-rate
    // line's preparing or GPU parts.
    #[cfg(feature = "diagnostics")]
    let started = std::time::Instant::now();
    let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
    #[cfg(feature = "diagnostics")]
    let locked = started.elapsed();
    if flush {
        state.flush_mesh(list);
    }
    f(list, &mut state);
    drop(state);
    #[cfg(feature = "diagnostics")]
    crate::copystat::recorded(started.elapsed(), locked, draw);
    #[cfg(not(feature = "diagnostics"))]
    let _ = draw;
}

/// [`host_list`], with the list's waiting emulated mesh calls recorded
/// first: for title commands recorded straight into the host list.
#[cfg(windows)]
#[track_caller]
fn flushed<'a>(this: This) -> Option<&'a crate::host::HostList> {
    let list = host_list(this)?;
    // SAFETY: the title passes one of our lists.
    let state = unsafe { &(*this.cast::<List>()).state };
    state.lock().unwrap_or_else(|e| e.into_inner()).flush_mesh(list);
    Some(list)
}

/// The host list behind a title list, if there is a host GPU.
#[cfg(windows)]
pub(crate) fn host_list<'a>(this: This) -> Option<&'a crate::host::HostList> {
    if this.is_null() {
        return None;
    }
    // SAFETY: the title passes one of our lists.
    unsafe { (*this.cast::<List>()).host.as_ref() }
}

pub(crate) extern "system" fn create_allocator(
    _: This,
    kind: u32,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    let allocator = Box::new(Allocator {
        object: Object::new(&ALLOCATOR_FUNCTIONS),
        kind,
    });
    object::hand_out(ALLOCATOR, allocator, iid, &ALLOCATOR_IIDS, out)
}

/// Lists start open, as in D3D12.
pub(crate) extern "system" fn create_list(
    _: This,
    _nodes: u32,
    kind: u32,
    allocator: This,
    pipeline: This,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    new_list(kind, allocator, pipeline, iid, out)
}

/// The console's list creation: type, flags, node mask and barrier batch
/// size in a description.
#[repr(C)]
#[derive(Debug)]
pub(crate) struct ListDesc {
    kind: u32,
    flags: u32,
    nodes: u32,
    barrier_batch: u32,
}

pub(crate) extern "system" fn create_list_x(
    _: This,
    desc: *const ListDesc,
    allocator: This,
    pipeline: This,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    tracing::debug!(?desc, "console command list");
    new_list(desc.kind, allocator, pipeline, iid, out)
}

fn new_list(
    kind: u32,
    allocator: This,
    pipeline: This,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    if allocator.is_null() {
        return E_INVALIDARG;
    }
    tracing::debug!(kind, "command list");
    let list = Box::new(List {
        object: if crate::device::newer() {
            Object::new(&NEWER_LIST_FUNCTIONS)
        } else {
            Object::new(&LIST_FUNCTIONS)
        },
        kind,
        put: [0; 5],
        reserved: [0; 64],
        graphics_root_headers: [0; 128],
        compute_root_headers: [0; 128],
        pipeline_shadow: [0; 8],
        newer: [0; 256],
        uploads: Default::default(),
        #[cfg(windows)]
        host: crate::host::host().and_then(|h| match h.new_list() {
            Ok(list) => Some(list),
            Err(e) => {
                tracing::warn!(error = %e, "no host command list");
                None
            }
        }),
        #[cfg(windows)]
        state: {
            let mut state = crate::draw::State::default();
            state.set_pipeline(pipeline);
            std::sync::Mutex::new(state)
        },
    });
    let hr = object::hand_out(LIST, list, iid, &LIST_IIDS, out);
    if hr == S_OK {
        crate::pipeline::bound(pipeline);
    }
    hr
}

extern "system" fn allocator_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &ALLOCATOR_IIDS).then_some(this);
    object::answer(ALLOCATOR, iid, found, out)
}
extern "system" fn allocator_release(this: This) -> u32 {
    object::release_boxed::<Allocator>(this)
}
/// Nothing is recorded, so there is nothing to free.
extern "system" fn allocator_reset(_: This) -> HRESULT {
    S_OK
}

extern "system" fn list_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(LIST, iid, object::is(iid, &LIST_IIDS).then_some(this), out)
}
extern "system" fn list_release(this: This) -> u32 {
    // A submission left running names its host list until it is complete.
    #[cfg(windows)]
    if let Some(host) = crate::host::host() {
        host.settle();
    }
    object::release_boxed::<List>(this)
}
extern "system" fn list_type(this: This) -> u32 {
    // SAFETY: `this` is one of our lists.
    unsafe { (*this.cast::<List>()).kind }
}
extern "system" fn close(this: This) -> HRESULT {
    #[cfg(windows)]
    if let Some(host) = flushed(this) {
        host.close();
    }
    S_OK
}
extern "system" fn reset(this: This, allocator: This, pipeline: This) -> HRESULT {
    if allocator.is_null() {
        return E_INVALIDARG;
    }
    // Every submission of the list has run: submissions are waited for, and
    // one left running (`VICTORY_ASYNC`) is completed first.
    #[cfg(windows)]
    if let Some(host) = crate::host::host() {
        host.settle();
    }
    // SAFETY: the title passes one of our lists.
    let uploads = unsafe { &(*this.cast::<List>()).uploads };
    uploads.lock().unwrap_or_else(|e| e.into_inner()).clear();
    #[cfg(windows)]
    with_state(this, |host, state| {
        host.reset();
        state.reset(pipeline);
    });
    crate::pipeline::bound(pipeline);
    #[cfg(not(windows))]
    let _ = this;
    S_OK
}

/// A resource barrier as titles pass it: type, flags, then a resource and
/// either a subresource and two states (transition) or a second resource
/// (aliasing). The same layout as the host's.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Barrier {
    kind: u32,
    flags: u32,
    first: This,
    second: u64,
    last: u64,
}

/// The barrier on host resources, or `None` if it names a resource the host
/// GPU does not have (buffers so far).
#[cfg(windows)]
fn host_barrier(list: &crate::host::HostList, b: &Barrier) -> Option<Barrier> {
    use windows::core::Interface;
    let host = |r: This| crate::resource::host_resource(r).map(|h| h.as_raw().cast_const().cast());
    match b.kind {
        0 => {
            // A split barrier's first half: its second half transitions.
            const BEGIN_ONLY: u32 = 1;
            if b.flags & BEGIN_ONLY != 0 {
                return None;
            }
            // shortcut: whole resources, from the state the list tracked
            // (`HostList::transition`); subresources are not told apart.
            let wanted = crate::host::texture_state(b.last as u32);
            let (texture, before) = list.transition(b.first, wanted)?;
            Some(Barrier {
                kind: 0,
                flags: 0,
                first: texture.as_raw().cast_const().cast(),
                second: 0xffff_ffff | (u64::from(before) << 32),
                last: u64::from(crate::host::legal_state(texture, wanted)),
            })
        }
        1 => Some(Barrier {
            first: if b.first.is_null() {
                b.first
            } else {
                host(b.first)?
            },
            second: if b.second == 0 {
                0
            } else {
                host(b.second as This)? as u64
            },
            ..*b
        }),
        2 => Some(Barrier {
            first: if b.first.is_null() {
                b.first
            } else {
                // No shader writes a texture whose host copy lost that use.
                const UNORDERED: u32 = 0x8;
                let texture = crate::resource::host_resource(b.first)?;
                if crate::host::legal_state(texture, UNORDERED) == 0 {
                    return None;
                }
                host(b.first)?
            },
            ..*b
        }),
        _ => None,
    }
}

/// An unordered access barrier on every resource: earlier shader writes
/// finish before later work reads or writes.
const UAV_BARRIER: Barrier = Barrier {
    kind: 2,
    flags: 0,
    first: std::ptr::null(),
    second: 0,
    last: 0,
};

/// Returns the console's barrier "actions" (none).
extern "system" fn barrier(this: This, count: u32, barriers: *const Barrier) -> u32 {
    #[cfg(windows)]
    if let Some(list) = flushed(this)
        && !barriers.is_null()
    {
        // SAFETY: the title passes `count` barriers.
        let barriers = unsafe { std::slice::from_raw_parts(barriers, count as usize) };
        let mut host: Vec<Barrier> = barriers
            .iter()
            .filter_map(|b| host_barrier(list, b))
            .collect();
        // Buffers have host copies, not resources the barrier can name:
        // a barrier on one waits for every shader write before it.
        if barriers.iter().any(|b| {
            b.kind != 1 && !b.first.is_null() && crate::resource::buffer_bytes(b.first).is_some()
        }) {
            host.push(UAV_BARRIER);
        }
        if !host.is_empty() {
            use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER;
            const _: () = assert!(size_of::<Barrier>() == size_of::<D3D12_RESOURCE_BARRIER>());
            // SAFETY: the same layout; borrowed resource pointers, never
            // released through this slice.
            let host = unsafe {
                std::slice::from_raw_parts(
                    host.as_ptr().cast::<D3D12_RESOURCE_BARRIER>(),
                    host.len(),
                )
            };
            #[cfg(feature = "diagnostics")]
            list.note_barrier("barrier (the title's)");
            list.gpu_op();
            // SAFETY: an open list and live resources.
            unsafe { list.list.ResourceBarrier(host) };
        }
    }
    0
}

/// Moves a title texture's host copy to `state` in the list, if needed.
#[cfg(windows)]
pub(crate) fn ensure_state(list: &crate::host::HostList, resource: This, state: u32) {
    use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATES as State;
    if let Some((texture, before)) = list.transition(resource, state) {
        let state = crate::host::legal_state(texture, state);
        let barrier = crate::host::transition(texture, State(before as i32), State(state as i32));
        // SAFETY: an open list and a live texture.
        unsafe { list.list.ResourceBarrier(&[barrier]) };
    }
}

#[cfg(windows)]
const COPY_DEST: u32 = 0x400;
#[cfg(windows)]
const COPY_SOURCE: u32 = 0x800;

/// `len` bytes at `offset` of a title buffer, if they are inside it.
#[cfg(windows)]
fn buffer_range(buffer: This, offset: u64, len: u64) -> Option<*mut u8> {
    let (data, size) = crate::resource::buffer_bytes(buffer)?;
    let end = offset.checked_add(len)?;
    if end > size {
        tracing::warn!(offset, len, size, "copy outside its buffer");
        return None;
    }
    // SAFETY: inside the buffer, checked above.
    Some(unsafe { data.add(offset as usize) })
}

/// Buffer to buffer: both are host memory, copied at submission.
extern "system" fn copy_buffer_region(
    this: This,
    dst: This,
    dst_offset: u64,
    src: This,
    src_offset: u64,
    len: u64,
) {
    #[cfg(windows)]
    if let Some(list) = flushed(this)
        && let Some(to) = buffer_range(dst, dst_offset, len)
        && let Some(from) = buffer_range(src, src_offset, len)
    {
        list.defer_copy(to, from, len as usize);
    }
    #[cfg(not(windows))]
    let _ = (this, dst, dst_offset, src, src_offset, len);
}

/// Whether the host refuses a copy between textures of host formats `to`
/// and `from`: a format and its stand-in (`resource::written_format`),
/// which the host does not copy between. Such a copy is left out.
#[cfg(windows)]
fn refused_copy(to: u32, from: u32) -> bool {
    let refused = crate::resource::mixes_stand_in(to, from);
    if refused {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!(to, from, "copy between a format and its stand-in left out"));
    }
    refused
}

extern "system" fn copy_resource(this: This, dst: This, src: This) {
    #[cfg(windows)]
    {
        let Some(list) = flushed(this) else {
            return;
        };
        if let (Some(to), Some(from)) = (
            crate::resource::host_resource(dst),
            crate::resource::host_resource(src),
        ) {
            // SAFETY: live resources.
            if refused_copy(unsafe { to.GetDesc() }.Format.0 as u32, unsafe { from.GetDesc() }.Format.0 as u32) {
                return;
            }
            // The native mirror blit runs as before, now first: a whole-target
            // copy of a native render target. When it ran, the D3D12 record
            // that only fed the D3D12 copy is skipped (`skip_mirrored_ops`):
            // the upload, the state barriers and `CopyResource`; readbacks
            // upload what they read again. The D3D12 copy goes stale, as it
            // already does at the first native draw into the target.
            let mut native_only = false;
            if let Some(vk) = crate::vk::global() {
                vk.invalidate_sampled_image(dst as usize);
                let src_key = src as usize;
                let dst_key = dst as usize;
                if vk.has_render_target(src_key) {
                    let (dw, dh, dfmt) = crate::resource::host_resource(dst)
                        .map(|r| {
                            // SAFETY: a live resource.
                            unsafe { r.GetDesc() }
                        })
                        .map(|d| (d.Width as u32, d.Height, crate::vk::dxgi_to_vk_format(crate::resource::pc_format(d.Format.0 as u32)).map_or(ash::vk::Format::R8G8B8A8_UNORM, |(f, _, _)| f)))
                        .unwrap_or((0, 0, ash::vk::Format::R8G8B8A8_UNORM));
                    native_only = vk.copy_render_target(src_key, dst_key, dw, dh, dfmt)
                        && crate::switch::kept("skip_mirrored_ops");
                }
            }
            if !native_only && crate::texture::title_written(from) {
                crate::texture::upload(list, src, from);
            }
            if !native_only {
                ensure_state(list, dst, COPY_DEST);
                ensure_state(list, src, COPY_SOURCE);
            }
            crate::texture::host_written_by(list, dst, None);
            if crate::queue::is_shown_plane(dst as usize) {
                static COPY_PLANE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
                if COPY_PLANE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 10 {
                    let src_vk = crate::vk::global().is_some_and(|v| v.has_render_target(src as usize));
                    tracing::info!(dst = dst as usize, src = src as usize, src_vk, "swapchain plane written by copy_resource");
                }
            }
            #[cfg(feature = "diagnostics")]
            list.note_op(|| format!("copy resource {src:?} to {dst:?}"));
            if !native_only {
                list.gpu_op();
                // SAFETY: an open list and live textures.
                unsafe { list.list.CopyResource(to, from) };
            }
        } else if let (Some((to, a)), Some((from, b))) = (
            crate::resource::buffer_bytes(dst),
            crate::resource::buffer_bytes(src),
        ) {
            list.defer_copy(to, from, a.min(b) as usize);
        }
    }
    #[cfg(not(windows))]
    let _ = (this, dst, src);
}

extern "system" fn copy_resource_x(this: This, dst: This, src: This, _flags: u32) {
    copy_resource(this, dst, src);
}

/// A copy location as titles pass it, laid out as the host's: a resource,
/// then a subresource index (type 0) or a placed footprint (type 1).
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct CopyLocation {
    resource: This,
    kind: u32,
    footprint: crate::resource::PlacedFootprint,
}

#[cfg(windows)]
impl CopyLocation {
    /// The subresource a location of kind 0 names (where a footprint would
    /// start).
    fn subresource(&self) -> u32 {
        self.footprint.offset as u32
    }
}

/// Texture to texture on the GPU; buffer to texture through an upload
/// buffer filled at submission; texture to buffer through one read back
/// after it ([`texture_to_buffer`]).
extern "system" fn copy_texture_region(
    this: This,
    dst: *const CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: *const CopyLocation,
    source_box: *const [u32; 6],
) {
    #[cfg(windows)]
    {
        use windows::Win32::Graphics::Direct3D12::{D3D12_BOX, D3D12_TEXTURE_COPY_LOCATION};
        use windows::core::Interface;
        const FOOTPRINT: u32 = 1;
        // SAFETY: the title passes both locations (null is tolerated).
        let (Some(list), Some(&dst), Some(&src)) =
            (flushed(this), unsafe { dst.as_ref() }, unsafe {
                src.as_ref()
            })
        else {
            return;
        };
        let Some(to) = crate::resource::host_resource(dst.resource) else {
            let source_box = (!source_box.is_null()).then(|| {
                // SAFETY: the title passes a whole box.
                unsafe { source_box.read_unaligned() }
            });
            if let Err(why) = texture_to_buffer(list, &dst, [x, y, z], &src, source_box) {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| {
                    tracing::warn!(why, footprint = ?dst.footprint, "texture not copied to a buffer");
                });
            }
            return;
        };
        let from_format = if src.kind == FOOTPRINT {
            Some(crate::resource::pc_format(src.footprint.format))
        } else {
            crate::resource::host_resource(src.resource)
                // SAFETY: a live resource.
                .map(|t| unsafe { t.GetDesc() }.Format.0 as u32)
        };
        // SAFETY: a live resource.
        if from_format.is_some_and(|f| refused_copy(unsafe { to.GetDesc() }.Format.0 as u32, f)) {
            return;
        }
        if crate::queue::is_shown_plane(dst.resource as usize) {
            static COPY_REGION_PLANE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            if COPY_REGION_PLANE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 10 {
                let src_vk = crate::vk::global().is_some_and(|v| v.has_render_target(src.resource as usize));
                tracing::info!(
                    dst = dst.resource as usize,
                    src = src.resource as usize,
                    src_kind = src.kind,
                    src_vk,
                    "swapchain plane written by copy_texture_region"
                );
            }
        }
        // The native mirror blit runs as before, now first: a whole-target
        // blit of a native render target. When it ran and the copy is the
        // whole resource (no box, mip 0 on both sides), the D3D12 record
        // that only fed the D3D12 copy is skipped (`skip_mirrored_ops`):
        // the upload, the state barriers and `CopyTextureRegion`; readbacks
        // upload what they read again. Boxed or per-mip copies keep their
        // D3D12 record, and the D3D12 copy goes stale, as it already does at
        // the first native draw into the target.
        let whole = src.kind != FOOTPRINT
            && dst.kind != FOOTPRINT
            && source_box.is_null()
            && src.subresource() == 0
            && dst.subresource() == 0;
        let mut native_only = false;
        if let Some(vk) = crate::vk::global() {
            let dst_key = dst.resource as usize;
            vk.invalidate_sampled_image(dst_key);
            let src_key = src.resource as usize;
            if src.kind != FOOTPRINT && vk.has_render_target(src_key) {
                let (dw, dh, dfmt) = crate::resource::host_resource(dst.resource)
                    .map(|r| {
                        // SAFETY: a live resource.
                        unsafe { r.GetDesc() }
                    })
                    .map(|d| (d.Width as u32, d.Height, crate::vk::dxgi_to_vk_format(crate::resource::pc_format(d.Format.0 as u32)).map_or(ash::vk::Format::R8G8B8A8_UNORM, |(f, _, _)| f)))
                    .unwrap_or((0, 0, ash::vk::Format::R8G8B8A8_UNORM));
                native_only = whole
                    && vk.copy_render_target(src_key, dst_key, dw, dh, dfmt)
                    && crate::switch::kept("skip_mirrored_ops");
            }
        }
        if native_only {
            crate::texture::host_written_by(
                list,
                dst.resource,
                (dst.kind != FOOTPRINT).then(|| dst.subresource()),
            );
            return;
        }
        let mut from = src;
        let _upload; // keeps the source alive while this call records it
        #[cfg(feature = "diagnostics")]
        let mut read = None;
        if src.kind == FOOTPRINT {
            let (Some(host), Some(bytes)) = (crate::host::host(), src.footprint.bytes()) else {
                return;
            };
            let Some(data) = buffer_range(src.resource, src.footprint.offset, bytes) else {
                return;
            };
            let Some((buffer, staging)) = list.upload(host, bytes) else {
                return;
            };
            // The list owns this mapped D3D12 upload buffer. Wine can report
            // its address as MEM_FREE, so use the host-upload path.
            list.defer_fill(staging, data, bytes as usize);
            from.resource = buffer.as_raw().cast_const().cast();
            from.footprint.offset = 0;
            #[cfg(feature = "diagnostics")]
            {
                // SAFETY: a live buffer.
                read = Some((unsafe { buffer.GetGPUVirtualAddress() }, bytes));
            }
            _upload = buffer;
        } else {
            let Some(texture) = crate::resource::host_resource(src.resource) else {
                return;
            };
            if crate::texture::title_written(texture) {
                crate::texture::upload(list, src.resource, texture);
            }
            ensure_state(list, src.resource, COPY_SOURCE);
            from.resource = texture.as_raw().cast_const().cast();
        }
        ensure_state(list, dst.resource, COPY_DEST);
        crate::texture::host_written_by(list, dst.resource, (dst.kind != FOOTPRINT).then(|| dst.subresource()));
        let mut to_location = dst;
        to_location.resource = to.as_raw().cast_const().cast();
        let host_box = (!source_box.is_null()).then(|| source_box.cast::<D3D12_BOX>());
        #[cfg(feature = "diagnostics")]
        {
            let text = || {
                // SAFETY: a live texture; the box is the title's or null.
                let (d, b) = unsafe { (to.GetDesc(), host_box.map(|b| *b)) };
                format!(
                    "copy to {:?} {}x{} f{} sub/kind {} at {x},{y},{z} from {:?} kind {} footprint {:?} box {b:?}",
                    dst.resource,
                    d.Width,
                    d.Height,
                    d.Format.0,
                    dst.kind,
                    src.resource,
                    src.kind,
                    (src.kind == FOOTPRINT).then_some(src.footprint)
                )
            };
            match read {
                Some(range) => list.note_read(text, range),
                None => list.note_op(text),
            }
        }
        const _: () =
            assert!(size_of::<CopyLocation>() == size_of::<D3D12_TEXTURE_COPY_LOCATION>());
        list.gpu_op();
        // SAFETY: an open list; both locations in the host's layout, naming
        // live resources; the box is the title's (same layout).
        unsafe {
            list.list.CopyTextureRegion(
                (&raw const to_location).cast(),
                x,
                y,
                z,
                (&raw const from).cast(),
                host_box,
            )
        };
    }
    #[cfg(not(windows))]
    let _ = (this, dst, x, y, z, src, source_box);
}

/// Reads a texture back into a title buffer: the host GPU copies it into
/// host memory, and its rows go to title memory once the list has run (only
/// the rows' own bytes, not the pitch between them).
///
/// shortcut: the buffer holds the texture after the submission: commands of
/// the same submission that read the buffer see what it held before.
#[cfg(windows)]
fn texture_to_buffer(
    list: &crate::host::HostList,
    dst: &CopyLocation,
    at: [u32; 3],
    src: &CopyLocation,
    source_box: Option<[u32; 6]>,
) -> Result<(), &'static str> {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::core::Interface;
    const FOOTPRINT: u32 = 1;
    const PITCH: u32 = 256;
    if dst.kind != FOOTPRINT || src.kind == FOOTPRINT {
        return Err("not from a texture to a buffer");
    }
    let texture = crate::resource::host_resource(src.resource).ok_or("no host texture")?;
    let host = crate::host::host().ok_or("no host")?;
    let (element, block) =
        crate::resource::element(dst.footprint.format).ok_or("a format of no known size")?;
    // The subresource as the host lays it out.
    let mut layout = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
    let mut total = u64::MAX;
    let depth;
    // SAFETY: a live texture; outputs for one subresource.
    let samples = unsafe {
        let desc = texture.GetDesc();
        host.device.GetCopyableFootprints(
            &desc,
            src.subresource(),
            1,
            0,
            Some(&mut layout),
            None,
            None,
            Some(&mut total),
        );
        depth = desc.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL.0 != 0;
        desc.SampleDesc.Count
    };
    if total == u64::MAX || samples > 1 {
        return Err("no such subresource, or a multisampled one");
    }
    let whole = layout.Footprint;
    if crate::resource::element(whole.Format.0 as u32) != Some((element, block)) {
        return Err("elements of another size");
    }
    let [left, top, front, right, bottom, back] =
        source_box.unwrap_or([0, 0, 0, whole.Width, whole.Height, whole.Depth]);
    if left >= right || top >= bottom || front >= back {
        return Ok(()); // an empty box copies nothing
    }
    if right > whole.Width || bottom > whole.Height || back > whole.Depth {
        return Err("a box outside the subresource");
    }
    let block = block as u32;
    if at.iter().take(2).any(|n| n % block != 0) || [left, top].iter().any(|n| n % block != 0) {
        return Err("a box not on a block");
    }
    // A box to the edge of a mip that ends inside a block takes the block
    // whole (the host's extents, checked above, are whole blocks).
    let (right, bottom) = (right.next_multiple_of(block), bottom.next_multiple_of(block));
    let f = &dst.footprint;
    let size = [right - left, bottom - top, back - front];
    let fits = |n: usize, bound: u32| at[n].checked_add(size[n]).is_some_and(|end| end <= bound);
    if !fits(0, f.width.next_multiple_of(block))
        || !fits(1, f.height.next_multiple_of(block))
        || !fits(2, f.depth)
    {
        return Err("a box outside the footprint");
    }
    // Depth is only copied whole, and compressed boxes have edge rules of
    // their own: for these the host copies the whole subresource.
    let all = depth || block > 1 || size == [whole.Width, whole.Height, whole.Depth];
    let (copied, origin) = if all {
        ([whole.Width, whole.Height, whole.Depth], [left, top, front])
    } else {
        (size, [0; 3])
    };
    let (row, rows) = (
        u64::from(size[0] / block) * element,
        u64::from(size[1] / block),
    );
    // In host memory of the list's own: the copied box's rows.
    let lines = u64::from(copied[1] / block);
    let pitch = (u64::from(copied[0] / block) * element).next_multiple_of(u64::from(PITCH));
    let (buffer, data) = host
        .shared_buffer(pitch * lines * u64::from(copied[2]))
        .ok_or("no host memory")?;
    list.keep(&buffer);
    // Where its rows go: offset of the first, then by row and by slice.
    let title_pitch = u64::from(f.row_pitch);
    let title_slice = title_pitch * u64::from(f.height.div_ceil(block));
    let first = u64::from(at[0] / block) * element
        + u64::from(at[1] / block) * title_pitch
        + u64::from(at[2]) * title_slice;
    let span = first
        + u64::from(size[2] - 1) * title_slice
        + (rows - 1) * title_pitch
        + row;
    let to = buffer_range(dst.resource, f.offset, span).ok_or("not inside a buffer")?;

    if crate::texture::title_written(texture) {
        crate::texture::upload(list, src.resource, texture);
    }
    ensure_state(list, src.resource, COPY_SOURCE);
    let from = CopyLocation {
        resource: texture.as_raw().cast_const().cast(),
        ..*src
    };
    let packed = CopyLocation {
        resource: buffer.as_raw().cast_const().cast(),
        kind: FOOTPRINT,
        footprint: crate::resource::PlacedFootprint {
            offset: 0,
            format: whole.Format.0 as u32,
            width: copied[0],
            height: copied[1],
            depth: copied[2],
            row_pitch: pitch as u32,
        },
    };
    let host_box = D3D12_BOX { left, top, front, right, bottom, back };
    #[cfg(feature = "diagnostics")]
    list.note_op(|| format!("read back {:?} to {:?} {f:?}", src.resource, dst.resource));
    list.gpu_op();
    // SAFETY: an open list; both locations in the host's layout, naming live
    // resources.
    unsafe {
        list.list.CopyTextureRegion(
            (&raw const packed).cast(),
            0,
            0,
            0,
            (&raw const from).cast(),
            (!all).then_some(&raw const host_box),
        )
    };
    // The box's first row in host memory.
    let start = data as u64
        + (u64::from(origin[2]) * lines + u64::from(origin[1] / block)) * pitch
        + u64::from(origin[0] / block) * element;
    let to = to as usize + first as usize;
    list.defer_read_back(move || {
        // Kept open while the rows are written.
        let _writing = crate::watch::gpu_writing(to, (span - first) as usize);
        #[cfg(feature = "diagnostics")]
        crate::trail::wrote(to, (span - first) as usize, "read back from a texture", None);
        for z in 0..u64::from(size[2]) {
            for y in 0..rows {
                let out = to as u64 + z * title_slice + y * title_pitch;
                let from = start + (z * lines + y) * pitch;
                crate::host::write_mapped(out as *mut u8, from as *const u8, row as usize);
            }
        }
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)] // the method's own arguments
extern "system" fn copy_texture_region_x(
    this: This,
    dst: *const CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: *const CopyLocation,
    source_box: *const [u32; 6],
    _flags: u32,
) {
    copy_texture_region(this, dst, x, y, z, src, source_box);
}

extern "system" fn resolve(
    this: This,
    dst: This,
    dst_sub: u32,
    src: This,
    src_sub: u32,
    format: u32,
) {
    #[cfg(windows)]
    if let Some(list) = flushed(this)
        && let (Some(to), Some(from)) = (
            crate::resource::host_resource(dst),
            crate::resource::host_resource(src),
        )
    {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_RESOLVE_MODE_AVERAGE, ID3D12GraphicsCommandList1,
        };
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
        use windows::core::Interface;
        const RESOLVE_DEST: u32 = 0x1000;
        const RESOLVE_SOURCE: u32 = 0x2000;
        ensure_state(list, dst, RESOLVE_DEST);
        ensure_state(list, src, RESOLVE_SOURCE);
        crate::texture::host_written_by(list, dst, Some(dst_sub));
        #[cfg(feature = "diagnostics")]
        list.note_op(|| format!("resolve {src:?} to {dst:?} format {format}"));
        list.gpu_op();
        // SAFETY: an open list and live textures; the region is inside both.
        unsafe {
            let (a, b) = (to.GetDesc(), from.GetDesc());
            let format = DXGI_FORMAT(format as i32);
            if (a.Width, a.Height) == (b.Width, b.Height) {
                list.list
                    .ResolveSubresource(to, dst_sub, from, src_sub, format);
            } else if let Ok(list1) = list.list.cast::<ID3D12GraphicsCommandList1>() {
                // The console clips a larger source to the destination.
                let rect = RECT {
                    left: 0,
                    top: 0,
                    right: a.Width.min(b.Width) as i32,
                    bottom: a.Height.min(b.Height) as i32,
                };
                list1.ResolveSubresourceRegion(
                    to,
                    dst_sub,
                    0,
                    0,
                    from,
                    src_sub,
                    Some(&rect),
                    format,
                    D3D12_RESOLVE_MODE_AVERAGE,
                );
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (this, dst, dst_sub, src, src_sub, format);
}

#[repr(C)]
pub(crate) struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

extern "system" fn clear_rtv(
    this: This,
    handle: u64,
    color: *const [f32; 4],
    count: u32,
    rects: *const Rect,
) {
    #[cfg(windows)]
    {
        let (Some(list), Some(record)) = (flushed(this), crate::descriptor::rtv_record(handle))
        else {
            return;
        };
        let (Some(texture), Some(host)) = (
            crate::resource::host_resource(record.resource),
            crate::host::host(),
        ) else {
            return;
        };
        // SAFETY: the title passes four floats (null is tolerated).
        let Some(color) = (unsafe { color.as_ref() }) else {
            return;
        };
        let rects = (count > 0 && !rects.is_null()).then(|| {
            // SAFETY: the title passes `count` rectangles, laid out as the host's.
            unsafe { std::slice::from_raw_parts(rects.cast(), count as usize) }
        });
        if !crate::resource::renderable(texture) {
            return;
        }
        // The native mirror clear runs as before, now first: a whole-target
        // clear. With no rectangles it is the whole op, so the D3D12 record
        // is skipped (`skip_mirrored_ops`): the state barrier, the view and
        // `ClearRenderTargetView`, which no native draw reads; the D3D12
        // copy goes stale, as it already does at the first native draw into
        // the target. With rectangles both run, as before.
        let native_clear = || {
            if crate::vk::active()
                && let Some(vk) = crate::vk::global()
                && vk.has_render_target(record.resource as usize)
            {
                vk.clear_render_target(record.resource as usize, *color)
            } else {
                false
            }
        };
        let skip = rects.is_none() && crate::switch::kept("skip_mirrored_ops");
        if skip && native_clear() {
            return;
        }
        const RENDER_TARGET: u32 = 0x4;
        let rtv = host.rtv(texture, record.desc().as_ref());
        // SAFETY: an open list, a fresh view of a live texture.
        unsafe {
            if let Some((_, before)) = list.transition(record.resource, RENDER_TARGET) {
                use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATES as State;
                list.list.ResourceBarrier(&[crate::host::transition(
                    texture,
                    State(before as i32),
                    State(RENDER_TARGET as i32),
                )]);
            }
            #[cfg(feature = "diagnostics")]
            list.note_op(|| format!("clear target {:#x} to {color:?}", record.resource as usize));
            if !skip {
                let _ = native_clear();
            }
            list.gpu_op();
            list.list.ClearRenderTargetView(rtv, color, rects);
        }
    }
    #[cfg(not(windows))]
    let _ = (this, handle, color, count, rects);
}

/// `ClearDepthStencilView(handle, flags, depth, stencil, count, rects)`;
/// flags: 1 depth, 2 stencil.
extern "system" fn clear_dsv(
    this: This,
    handle: u64,
    flags: u32,
    depth: f32,
    stencil: u8,
    count: u32,
    rects: *const Rect,
) {
    #[cfg(windows)]
    {
        use windows::Win32::Graphics::Direct3D12::D3D12_CLEAR_FLAGS;
        let (Some(list), Some(record)) = (flushed(this), crate::descriptor::dsv_record(handle))
        else {
            return;
        };
        let (Some(texture), Some(host)) = (
            crate::resource::host_resource(record.resource),
            crate::host::host(),
        ) else {
            return;
        };
        let rects = (count > 0 && !rects.is_null()).then(|| {
            // SAFETY: the title passes `count` rectangles, laid out as the host's.
            unsafe { std::slice::from_raw_parts(rects.cast(), count as usize) }
        });
        const DEPTH_WRITE: u32 = 0x10;
        // The native mirror clears depth, whole-target, as before now first.
        // With no rectangles and no stencil asked it is the whole op, so the
        // D3D12 record is skipped (`skip_mirrored_ops`): the state barrier,
        // the view and `ClearDepthStencilView`; the D3D12 copy goes stale, as
        // it already does at the first native draw into the target.
        let native_clear = || {
            if crate::vk::active()
                && let Some(vk) = crate::vk::global()
                && flags & 1 != 0
                && vk.has_depth_target(record.resource as usize)
            {
                vk.clear_depth_target(record.resource as usize, depth)
            } else {
                false
            }
        };
        let skip = rects.is_none() && flags & 2 == 0 && crate::switch::kept("skip_mirrored_ops");
        if skip && native_clear() {
            return;
        }
        ensure_state(list, record.resource, DEPTH_WRITE);
        let dsv = host.dsv(texture, record.depth_desc().as_ref());
        #[cfg(feature = "diagnostics")]
        list.note_op(|| {
            format!("clear depth {:#x} flags {flags} depth {depth} stencil {stencil}", record.resource as usize)
        });
        if !skip {
            let _ = native_clear();
        }
        list.gpu_op();
        // SAFETY: an open list, a fresh view of a live texture.
        unsafe {
            list.list
                .ClearDepthStencilView(dsv, D3D12_CLEAR_FLAGS(flags as i32 & 3), depth, stencil, rects)
        };
    }
    #[cfg(not(windows))]
    let _ = (this, handle, flags, depth, stencil, count, rects);
}

/// `CopyMemoryToMemoryX(destination, source, size, flags)`: GPU addresses
/// are title memory, copied at submission like buffer copies (if mapped).
extern "system" fn copy_memory(this: This, dst: u64, src: u64, len: u64, _flags: u32) {
    #[cfg(windows)]
    if let Some(list) = flushed(this)
        && dst != 0
        && src != 0
    {
        let len = len as usize;
        list.defer(move || {
            if crate::texture::committed(src as *const u8, len)
                && crate::texture::committed(dst as *const u8, len)
            {
                // SAFETY: both ranges are committed title memory.
                unsafe { std::ptr::copy(src as *const u8, dst as *mut u8, len) };
            }
        });
    }
    #[cfg(not(windows))]
    let _ = (this, dst, src, len);
}

/// `DriverHintX(feature, value)`: no hints for the host.
extern "system" fn driver_hint(_: This, _feature: u64, _value: u64) -> u64 {
    0
}

/// `DispatchX` flag: the counts are threads in each dimension, not groups
/// (the last group in a dimension runs only the threads left).
const THREAD_DIMENSIONS: u32 = 0x20;

/// Groups of `group` threads that cover `threads` in each dimension.
pub(crate) fn thread_groups(threads: [u32; 3], group: [u32; 3]) -> [u32; 3] {
    std::array::from_fn(|k| threads[k].div_ceil(group[k].max(1)))
}

/// Whether those groups hold threads past the counts: the last group in
/// some dimension is not whole.
pub(crate) fn part_group(threads: [u32; 3], group: [u32; 3]) -> bool {
    (0..3).any(|k| !threads[k].is_multiple_of(group[k].max(1)))
}

/// `DispatchX(x, y, z, flags)`: a dispatch with console flags. The
/// ray-tracing builder dispatches this way, with its counts in threads
/// ([`THREAD_DIMENSIONS`]): taken as groups, a count of 1606 threads ran
/// 1606 groups of 64, and their nodes went megabytes past the structure,
/// over other memory. The groups covering the counts run; where the last
/// is not whole, the console launches only the threads within the counts
/// (programs count their lanes, `s_bcnt1 exec`, and write one record per
/// lane), and so does the host (`draw::State::dispatch_threads`). Other
/// flags tune the console's wave launch and caches.
extern "system" fn dispatch_x(this: This, x: u32, y: u32, z: u32, flags: u32) {
    // Diagnostics: the flags and counts, the first few of each flag set,
    // then every 4096th call.
    #[cfg(feature = "diagnostics")]
    {
        use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
        static SEEN: AtomicU64 = AtomicU64::new(0);
        static BY_FLAGS: std::sync::Mutex<Vec<(u32, u32)>> = std::sync::Mutex::new(Vec::new());
        let seen = SEEN.fetch_add(1, Relaxed) + 1;
        let first = {
            let mut by = BY_FLAGS.lock().unwrap_or_else(|e| e.into_inner());
            match by.iter_mut().find(|f| f.0 == flags) {
                Some(f) => {
                    f.1 += 1;
                    f.1 <= 12
                }
                None => {
                    by.push((flags, 1));
                    true
                }
            }
        };
        if first || seen.is_multiple_of(4096) {
            let mut shaders = String::new();
            #[cfg(windows)]
            with_setter_state(this, |_, state| shaders = state.pipeline_name());
            tracing::info!(x, y, z, flags = format_args!("{flags:#x}"), seen, shaders = %shaders, "probe: DispatchX");
        }
    }
    #[cfg(windows)]
    if flags & THREAD_DIMENSIONS != 0 {
        state::dispatch_threads(this, [x, y, z]);
    } else {
        state::dispatch(this, x, y, z);
    }
    #[cfg(not(windows))]
    {
        let _ = (this, x, y, z, flags);
        count_dispatch();
    }
}

/// `BeginQuery`/`EndQuery(heap, type, index)`: queries are answered when
/// resolved.
extern "system" fn query_mark(_: This, _heap: This, _kind: u32, _index: u32) {}

/// `ResolveQueryData(heap, type, first, count, buffer, offset)`: writes
/// each query's result into the buffer once the list has run. Timestamps
/// (type 2) are the GPU clock then; occlusion counts (0) say a million
/// samples passed and binary occlusion (1) visible, so nothing is culled
/// by a query.
/// shortcut: no query runs on the host GPU; results are plausible values,
/// not measured ones (time spans come out as the submission's length).
extern "system" fn resolve_queries(
    this: This,
    _heap: This,
    kind: u32,
    _first: u32,
    count: u32,
    buffer: This,
    offset: u64,
) {
    const OCCLUSION: u32 = 0;
    const BINARY: u32 = 1;
    const TIMESTAMP: u32 = 2;
    const PIPELINE_STATISTICS: u32 = 3;
    let Some((data, size)) = crate::resource::buffer_bytes(buffer) else {
        return;
    };
    let (what, bytes) = match kind {
        OCCLUSION => (Written::Value(1 << 20), 8),
        BINARY => (Written::Value(1), 8),
        TIMESTAMP => (Written::GpuTimestamp, 8),
        PIPELINE_STATISTICS => (Written::Value(0), 88),
        _ => (Written::Value(0), 16),
    };
    let Some(end) = offset.checked_add(u64::from(count) * bytes) else {
        return;
    };
    if end > size {
        return;
    }
    for i in 0..u64::from(count) {
        // Wider results are written as 8-byte pieces.
        for piece in 0..bytes / 8 {
            // SAFETY: inside the buffer, checked above.
            let at = unsafe { data.add((offset + i * bytes + piece * 8) as usize) };
            let what = if piece == 0 { what } else { Written::Value(0) };
            defer_write(this, at as u64, what, 8);
        }
    }
}

/// IUnknown 3, object 4, device child 1, allocator 2.
static ALLOCATOR_FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<ALLOCATOR, 24>());
    f[0] = allocator_query as *const ();
    f[2] = allocator_release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    f[8] = allocator_reset as *const (); // 0x40
    f[9] = object::ignore as *const (); // 0x48 allocation callback
    Table(f)
};

extern "system" fn set_pipeline(this: This, pipeline: This) {
    crate::pipeline::bound(pipeline);
    #[cfg(windows)]
    with_setter_state(this, |_, state| state.set_pipeline(pipeline));
    #[cfg(not(windows))]
    let _ = this;
}

/// Pipeline syncs: waits for earlier work and cache flushes, at the top or
/// bottom of the pipe `(flags, control, address, size)`. The title orders
/// dependent compute passes with them (its BVH refit reads the nodes the
/// dispatch before wrote) where it gives no barrier, and a host list runs
/// dispatches without a barrier between them at once: one barrier on
/// every shader write. Submissions are waited for, so nothing more.
/// shortcut: every sync records that barrier, whatever its flags (which name what to
/// drain or flush; not decoded): never too little, at times more than the
/// console waits.
extern "system" fn sync(this: This, flags: u32, control: u32, address: u64, size: u64) {
    // Diagnostics: the first few syncs' arguments, then every 4096th.
    #[cfg(feature = "diagnostics")]
    {
        use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
        static SEEN: AtomicU64 = AtomicU64::new(0);
        let seen = SEEN.fetch_add(1, Relaxed) + 1;
        if seen <= 30 || seen.is_multiple_of(4096) {
            tracing::info!(flags = format_args!("{flags:#x}"), control = format_args!("{control:#x}"), address = format_args!("{address:#x}"), size, seen, "probe: a list's pipeline sync");
        }
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = (flags, control, address, size);
    #[cfg(windows)]
    if let Some(list) = flushed(this) {
        list.order_shader_writes("sync (the title's, as one on every shader write)");
    }
    #[cfg(not(windows))]
    let _ = this;
}

/// Reset with console flags `(allocator, pipeline, flags)`; the flags only
/// tune the console's command memory.
extern "system" fn reset_x(this: This, allocator: This, pipeline: This, _flags: u32) -> HRESULT {
    reset(this, allocator, pipeline)
}

/// Newer lists' 0x4a0 `(size, alignment) -> pointer`: memory the list
/// owns until it is reset, which the CPU writes and the GPU reads at the
/// same address; null on failure. The title's BVH builder puts
/// its instance descriptions there, and writes through whatever is returned
/// as a pointer (so never an error code).
extern "system" fn allocate_upload(this: This, size: u64, alignment: u64) -> *mut u8 {
    let align = usize::try_from(alignment).unwrap_or(0).max(16);
    let Some(len) = usize::try_from(size).ok().and_then(|s| s.checked_add(align)) else {
        return std::ptr::null_mut();
    };
    if this.is_null() || !align.is_power_of_two() {
        return std::ptr::null_mut();
    }
    let Some(block) = Upload::new(len) else {
        return std::ptr::null_mut();
    };
    let start = block.start();
    // SAFETY: the offset is below `align`, so `size` bytes fit after it.
    let at = unsafe { start.add(start.align_offset(align)) };
    // SAFETY: the title passes one of our lists.
    let uploads = unsafe { &(*this.cast::<List>()).uploads };
    uploads.lock().unwrap_or_else(|e| e.into_inner()).push(block);
    at
}

/// Memory [`allocate_upload`] hands out, zeroed, freed when the list is
/// reset. On Windows it lies in [4 GiB, 2^40), where translated shaders
/// find title memory by address (`crate::memory`; the console's GPU
/// addresses have 40 bits), and is a buffer of its own to the host copies
/// (`crate::shadow`), so its copy is exactly it.
struct Upload {
    #[cfg(windows)]
    at: usize,
    #[cfg(windows)]
    len: usize,
    #[cfg(not(windows))]
    block: Vec<u8>,
}

impl Upload {
    #[cfg(windows)]
    fn new(len: usize) -> Option<Upload> {
        use windows_sys::Win32::System::Memory::{
            MEM_ADDRESS_REQUIREMENTS, MEM_COMMIT, MEM_EXTENDED_PARAMETER, MEM_RESERVE,
            MemExtendedParameterAddressRequirements, PAGE_READWRITE, VirtualAlloc2,
        };
        const MEM_WRITE_WATCH: u32 = 0x20_0000;
        let mut requirements = MEM_ADDRESS_REQUIREMENTS {
            LowestStartingAddress: (1usize << 32) as *mut _,
            HighestEndingAddress: ((1usize << 40) - 1) as *mut _,
            Alignment: 0,
        };
        let mut parameter = MEM_EXTENDED_PARAMETER::default();
        parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
        parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
        // Watched like the title's pools: copies take only written pages.
        // SAFETY: a fresh allocation; the parameter points at `requirements`,
        // which outlives the call.
        let at = unsafe {
            VirtualAlloc2(
                std::ptr::null_mut(),
                std::ptr::null(),
                len,
                MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
                PAGE_READWRITE,
                &mut parameter,
                1,
            )
        } as usize;
        if at == 0 {
            return None;
        }
        crate::shadow::register(at, at as u64, len as u64);
        Some(Upload { at, len })
    }

    #[cfg(not(windows))]
    fn new(len: usize) -> Option<Upload> {
        Some(Upload {
            block: vec![0; len],
        })
    }

    fn start(&self) -> *mut u8 {
        #[cfg(windows)]
        return self.at as *mut u8;
        #[cfg(not(windows))]
        return self.block.as_ptr().cast_mut();
    }
}

#[cfg(windows)]
impl Drop for Upload {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
        crate::shadow::unregister(self.at, self.at as u64);
        // Not guarded any more: memory allocated here next is new.
        crate::watch::title_memory_remapped(self.at, self.len);
        // SAFETY: our allocation; lists that still use its copy hold that.
        unsafe { VirtualFree(self.at as *mut _, 0, MEM_RELEASE) };
    }
}

// SAFETY: plain memory, handed out once.
#[cfg(windows)]
unsafe impl Send for Upload {}

/// Draw state the host has no use for (root signatures: ours come with
/// the pipeline; depth bounds, depth order and shading rate hints): any
/// arguments, nothing returned.
extern "system" fn ignored_state(_: This) {}

/// The title's draw state, kept for its draws or
/// set on the host list at once. Without a host GPU these do nothing.
#[cfg(windows)]
mod state {
    use super::{This, flushed, with_draw_state, with_setter_state, with_state};
    use crate::draw::{IndexView, VertexView};
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT;

    /// `count` items at `items`, or none.
    fn items<'a, T>(items: *const T, count: u32) -> &'a [T] {
        if items.is_null() || count == 0 {
            return &[];
        }
        // SAFETY: the title passes `count` items.
        unsafe { std::slice::from_raw_parts(items, count as usize) }
    }

    pub(super) extern "system" fn topology(this: This, topology: u32) {
        with_setter_state(this, |list, s| s.set_topology(list, topology));
    }
    pub(super) extern "system" fn viewports(
        this: This,
        count: u32,
        viewports: *const D3D12_VIEWPORT,
    ) {
        if let Some(list) = flushed(this) {
            crate::draw::viewports(list, items(viewports, count));
        }
    }
    pub(super) extern "system" fn scissors(this: This, count: u32, rects: *const RECT) {
        if let Some(list) = flushed(this) {
            crate::draw::scissors(list, items(rects, count));
        }
    }
    pub(super) extern "system" fn blend_factor(this: This, factor: *const [f32; 4]) {
        if let Some(list) = flushed(this) {
            // SAFETY: the title passes four floats or null.
            crate::draw::blend_factor(list, unsafe { factor.as_ref() });
        }
    }
    pub(super) extern "system" fn stencil_ref(this: This, reference: u32) {
        if let Some(list) = flushed(this) {
            crate::draw::stencil_ref(list, reference);
        }
    }
    pub(super) extern "system" fn heaps(this: This, count: u32, heaps: *const This) {
        with_setter_state(this, |_, s| s.set_heaps(items(heaps, count)));
    }
    /// `ClearUnorderedAccessViewUint(GPU handle, CPU handle, resource,
    /// values, rectangle count, rectangles)`.
    pub(super) extern "system" fn clear_unordered_uint(
        this: This,
        _gpu: u64,
        cpu: u64,
        _resource: This,
        values: *const [u32; 4],
        count: u32,
        rects: *const RECT,
    ) {
        clear_unordered(this, cpu, values, false, items(rects, count));
    }
    /// `ClearUnorderedAccessViewFloat`, the same with four floats.
    pub(super) extern "system" fn clear_unordered_float(
        this: This,
        _gpu: u64,
        cpu: u64,
        _resource: This,
        values: *const [u32; 4],
        count: u32,
        rects: *const RECT,
    ) {
        clear_unordered(this, cpu, values, true, items(rects, count));
    }
    fn clear_unordered(this: This, cpu: u64, values: *const [u32; 4], float: bool, rects: &[RECT]) {
        // SAFETY: the title passes four values (null is tolerated).
        let Some(&values) = (unsafe { values.as_ref() }) else {
            return;
        };
        with_state(this, |list, s| {
            s.clear_unordered(list, cpu, values, float, rects);
        });
    }
    pub(super) extern "system" fn compute_table(this: This, slot: u32, handle: u64) {
        with_setter_state(this, |_, s| s.set_table(true, slot, handle));
    }
    pub(super) extern "system" fn graphics_table(this: This, slot: u32, handle: u64) {
        with_setter_state(this, |_, s| s.set_table(false, slot, handle));
    }
    pub(super) extern "system" fn compute_constant(this: This, slot: u32, value: u32, offset: u32) {
        with_setter_state(this, |_, s| s.set_constants(true, slot, &[value], offset));
    }
    pub(super) extern "system" fn graphics_constant(
        this: This,
        slot: u32,
        value: u32,
        offset: u32,
    ) {
        with_setter_state(this, |_, s| s.set_constants(false, slot, &[value], offset));
    }
    pub(super) extern "system" fn compute_constants(
        this: This,
        slot: u32,
        count: u32,
        values: *const u32,
        offset: u32,
    ) {
        with_setter_state(this, |_, s| {
            s.set_constants(true, slot, items(values, count), offset)
        });
    }
    pub(super) extern "system" fn graphics_constants(
        this: This,
        slot: u32,
        count: u32,
        values: *const u32,
        offset: u32,
    ) {
        with_setter_state(this, |_, s| {
            s.set_constants(false, slot, items(values, count), offset)
        });
    }
    /// Root constant buffer, shader resource and unordered access views.
    pub(super) extern "system" fn compute_view(this: This, slot: u32, address: u64) {
        with_setter_state(this, |_, s| s.set_view(true, slot, address));
    }
    pub(super) extern "system" fn graphics_view(this: This, slot: u32, address: u64) {
        with_setter_state(this, |_, s| s.set_view(false, slot, address));
    }
    pub(super) extern "system" fn index_buffer(this: This, view: *const IndexView) {
        // SAFETY: the title passes a view or null.
        with_setter_state(this, |_, s| s.set_index_buffer(unsafe { view.as_ref() }));
    }
    pub(super) extern "system" fn vertex_buffers(
        this: This,
        start: u32,
        count: u32,
        views: *const VertexView,
    ) {
        with_setter_state(this, |_, s| {
            if views.is_null() {
                s.clear_vertex_buffers(start, count);
            } else {
                s.set_vertex_buffers(start, items(views, count));
            }
        });
    }
    /// `(count, handles, one range, depth)`: with one range, the handles
    /// follow the first at the render target view size (128 bytes).
    pub(super) extern "system" fn targets(
        this: This,
        count: u32,
        handles: *const u64,
        one_range: i32,
        depth: *const u64,
    ) {
        let handles: Vec<u64> = if one_range != 0 && !handles.is_null() {
            // SAFETY: the title passes the first handle.
            let first = unsafe { *handles };
            (0..u64::from(count)).map(|i| first + 128 * i).collect()
        } else {
            items(handles, count).to_vec()
        };
        // SAFETY: the title passes a handle or null.
        let depth = unsafe { depth.as_ref() }.copied().unwrap_or(0);
        with_state(this, |list, s| s.set_targets(list, &handles, depth));
    }
    pub(super) extern "system" fn draw(
        this: This,
        vertices: u32,
        instances: u32,
        first: u32,
        first_instance: u32,
    ) {
        super::count_draw();
        with_draw_state(this, |list, s| {
            s.draw(list, vertices, instances, first, first_instance)
        });
    }
    pub(super) extern "system" fn dispatch(this: This, x: u32, y: u32, z: u32) {
        super::count_dispatch();
        with_draw_state(this, |list, s| s.dispatch(list, x, y, z));
    }
    /// A dispatch counted in threads.
    pub(super) fn dispatch_threads(this: This, threads: [u32; 3]) {
        super::count_dispatch();
        with_draw_state(this, |list, s| s.dispatch_threads(list, threads));
    }
    /// `DispatchMesh(x, y, z)` (the PC method of List6); the title's mesh
    /// programs take `x` groups only.
    pub(super) extern "system" fn dispatch_mesh(this: This, x: u32, y: u32, z: u32) {
        super::count_draw();
        if y * z != 1 {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!(x, y, z, "a mesh dispatch with y or z groups"));
        }
        with_draw_state(this, |list, s| s.dispatch_mesh(list, x));
    }
    /// `DispatchMeshX(x, flags, indirect arguments, payload)`.
    /// shortcut: dispatches whose group count is in GPU memory (indirect)
    /// are dropped; make them ExecuteIndirect when the title uses them.
    pub(super) extern "system" fn dispatch_mesh_x(
        this: This,
        x: u32,
        _flags: u64,
        indirect: u64,
        _payload: u64,
    ) {
        super::count_draw();
        if indirect != 0 {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!("indirect mesh dispatches dropped"));
            return;
        }
        with_draw_state(this, |list, s| s.dispatch_mesh(list, x));
    }
    pub(super) extern "system" fn draw_indexed(
        this: This,
        indices: u32,
        instances: u32,
        first: u32,
        base: i32,
        first_instance: u32,
    ) {
        super::count_draw();
        with_draw_state(this, |list, s| {
            s.draw_indexed(list, indices, instances, first, base, first_instance)
        });
    }
}

/// Without a host GPU every draw state call is ignored.
#[cfg(not(windows))]
mod state {
    pub(super) use super::dispatch;
    pub(super) use super::draw;
    pub(super) use super::draw as draw_indexed;
    pub(super) use super::draw as dispatch_mesh;
    pub(super) use super::draw as dispatch_mesh_x;
    pub(super) use super::ignored_state as blend_factor;
    pub(super) use super::ignored_state as clear_unordered_float;
    pub(super) use super::ignored_state as clear_unordered_uint;
    pub(super) use super::ignored_state as compute_constant;
    pub(super) use super::ignored_state as compute_constants;
    pub(super) use super::ignored_state as compute_table;
    pub(super) use super::ignored_state as compute_view;
    pub(super) use super::ignored_state as graphics_constant;
    pub(super) use super::ignored_state as graphics_constants;
    pub(super) use super::ignored_state as graphics_table;
    pub(super) use super::ignored_state as graphics_view;
    pub(super) use super::ignored_state as heaps;
    pub(super) use super::ignored_state as index_buffer;
    pub(super) use super::ignored_state as scissors;
    pub(super) use super::ignored_state as stencil_ref;
    pub(super) use super::ignored_state as targets;
    pub(super) use super::ignored_state as topology;
    pub(super) use super::ignored_state as vertex_buffers;
    pub(super) use super::ignored_state as viewports;
}

fn count_draw() {
    DRAWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Without a host GPU API (builds other than Windows) draws and dispatches
/// are only counted, per frame, for the log.
#[cfg(not(windows))]
extern "system" fn draw(_: This) {
    count_draw();
}

/// `ExecuteIndirect(signature, max count, arguments, offset, count buffer,
/// offset)`. The title's signatures (title+0x2479466, 2026-11-24)
/// hold one argument each: draw (stride 16), indexed draw (20), dispatch
/// (12), mesh dispatch (12), and the console's single-pass dispatch, type
/// 105 (stride 12: the three group counts; its flags live in the
/// signature, the title passes none), run as a plain dispatch. They run
/// through the host's indirect execution (`State::execute_indirect`).
/// shortcut: signatures that change root arguments are dropped (logged
/// once per signature).
extern "system" fn execute_indirect(
    this: This,
    signature: This,
    max: u32,
    arguments: This,
    offset: u64,
    count: This,
    count_offset: u64,
) {
    count_draw();
    let Some((stride, args)) = crate::signature::layout(signature) else {
        return;
    };
    let address = crate::resource::buffer_bytes(arguments).map(|(p, _)| p as u64 + offset);
    let counter = crate::resource::buffer_bytes(count).map(|(p, _)| p as u64 + count_offset);
    let mut ran = false;
    #[cfg(windows)]
    if let ([[kind, ..]], Some(address)) = (args, address)
        && (count.is_null() || counter.is_some())
    {
        const DISPATCH: u32 = 2;
        const DISPATCH_SINGLE: u32 = 105;
        let kind = if *kind == DISPATCH_SINGLE { DISPATCH } else { *kind };
        with_indirect_state(this, |list, s| {
            ran = s.execute_indirect(list, (kind, stride, max), address, counter);
        });
    } else {
        #[cfg(all(windows, feature = "diagnostics"))]
        crate::pipeline::note_why(format!(
            "indirect signature {args:?}: arguments in a buffer {}, count in a buffer {}",
            address.is_some(),
            count.is_null() || counter.is_some()
        ));
    }
    if ran {
        return;
    }
    INDIRECT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    static SEEN: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if !seen.contains(&(signature as usize)) {
        seen.push(signature as usize);
        tracing::info!(
            stride,
            ?args,
            max,
            address = ?address.map(|a| format!("{a:#x}")),
            counted = !count.is_null(),
            "indirect execution dropped (first time for this signature)"
        );
    }
}

/// Indirect executions dropped since the last call.
pub(crate) fn take_indirect() -> u64 {
    INDIRECT.swap(0, std::sync::atomic::Ordering::Relaxed)
}
static INDIRECT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
fn count_dispatch() {
    DISPATCHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}
#[cfg(not(windows))]
extern "system" fn dispatch(_: This) {
    count_dispatch();
}
static DRAWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DISPATCHES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Draws (any kind, mesh and indirect included) and compute dispatches
/// recorded since the last call.
pub(crate) fn take_counts() -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (DRAWS.swap(0, Relaxed), DISPATCHES.swap(0, Relaxed))
}

/// A GPU wait for a memory value `(address, comparison, reference, ...)`.
/// Lists run one after another and to completion, so a value another queue
/// or the CPU has to write first cannot be waited for; nothing to do.
extern "system" fn wait_value32(this: This, address: u64, comparison: u32, reference: u64) {
    note_wait(this, address, comparison, reference, 4);
}
extern "system" fn wait_value64(this: This, address: u64, comparison: u32, reference: u64) {
    note_wait(this, address, comparison, reference, 8);
}
/// Diagnostics: the wait is checked when the list is submitted
/// (`HostList::note_memory_wait`).
fn note_wait(this: This, address: u64, comparison: u32, reference: u64, bytes: usize) {
    #[cfg(all(windows, feature = "diagnostics"))]
    if let Some(list) = flushed(this) {
        list.note_memory_wait(address, comparison, reference, bytes);
    }
    #[cfg(not(all(windows, feature = "diagnostics")))]
    let _ = (this, address, comparison, reference, bytes);
}

/// The enhanced barriers `(group count, groups)`: buffer, texture and
/// global barriers with layouts instead of states. Every host use of a
/// title texture (clears, copies) moves its host copy to the state it needs
/// first, so only their ordering matters: one barrier on every shader
/// write (the title's buffer barriers order compute passes).
extern "system" fn barrier_groups(this: This, count: u32, _groups: *const u8) {
    #[cfg(windows)]
    if count > 0
        && let Some(list) = flushed(this)
    {
        list.order_shader_writes("barrier-groups (the title's, as one on every shader write)");
    }
    #[cfg(not(windows))]
    let _ = (this, count);
}

/// The bottom-of-pipe value writes `(address, value, flush, flags)`, 32 and
/// 64 bits: done when the list has run, as the GPU would. Flag 1 writes the
/// GPU timestamp instead (64-bit form), flag 2 the system timestamp.
extern "system" fn write32(this: This, address: u64, value: u32, _flush: u32, _flags: u32) {
    defer_write(this, address, Written::Value(u64::from(value)), 4);
}
extern "system" fn write64(this: This, address: u64, value: u64, _flush: u32, flags: u32) {
    const GPU_TIMESTAMP: u32 = 1;
    const SYSTEM_TIMESTAMP: u32 = 2;
    let what = match flags {
        GPU_TIMESTAMP => Written::GpuTimestamp,
        SYSTEM_TIMESTAMP => Written::SystemTimestamp,
        _ => Written::Value(value),
    };
    defer_write(this, address, what, 8);
}

fn defer_write(this: This, address: u64, what: Written, bytes: usize) {
    if address == 0 {
        return;
    }
    #[cfg(windows)]
    if let Some(list) = flushed(this) {
        list.defer_write(address as *mut u8, what, bytes);
        return;
    }
    let _ = this;
    // Without a host GPU nothing runs later: write now.
    what.write(address as *mut u8, bytes);
}

/// The list methods by their slot in older titles' lists (the 2020-era
/// layout): IUnknown 3, object 4, device child 1, list 1, graphics list 96
/// (59 as on PC, then console ones), then versions 1-6 (6 + 1 + 1 + 11 + 3
/// + 13): 140 slots.
const METHODS: [(usize, *const ()); 52] = [
    (0, list_query as *const ()),
    (2, list_release as *const ()),
    (7, object::parent_device as *const ()),      // 0x38
    (8, list_type as *const ()),                  // 0x40
    (9, close as *const ()),                      // 0x48
    (10, reset as *const ()),                     // 0x50
    (12, state::draw as *const ()),               // 0x60 instanced
    (13, state::draw_indexed as *const ()),       // 0x68 indexed
    (14, state::dispatch as *const ()),           // 0x70
    (15, copy_buffer_region as *const ()),        // 0x78
    (16, copy_texture_region as *const ()),       // 0x80
    (17, copy_resource as *const ()),             // 0x88
    (19, resolve as *const ()),                   // 0x98
    (20, state::topology as *const ()),           // 0xa0
    (21, state::viewports as *const ()),          // 0xa8
    (22, state::scissors as *const ()),           // 0xb0
    (23, state::blend_factor as *const ()),       // 0xb8
    (24, state::stencil_ref as *const ()),        // 0xc0
    (25, set_pipeline as *const ()),              // 0xc8
    (26, barrier as *const ()),                   // 0xd0
    (32, state::heaps as *const ()),              // 0x100
    (33, ignored_state as *const ()),             // 0x108 compute root signature
    (34, ignored_state as *const ()),             // 0x110 graphics root signature
    (35, state::compute_table as *const ()),      // 0x118
    (36, state::graphics_table as *const ()),     // 0x120
    (37, state::compute_constant as *const ()),   // 0x128
    (38, state::graphics_constant as *const ()),  // 0x130
    (39, state::compute_constants as *const ()),  // 0x138
    (40, state::graphics_constants as *const ()), // 0x140
    (41, state::compute_view as *const ()),       // 0x148 CBV
    (42, state::graphics_view as *const ()),      // 0x150 CBV
    (43, state::compute_view as *const ()),       // 0x158 SRV
    (44, state::graphics_view as *const ()),      // 0x160 SRV
    (45, state::compute_view as *const ()),       // 0x168 UAV
    (46, state::graphics_view as *const ()),      // 0x170 UAV
    (47, state::index_buffer as *const ()),       // 0x178
    (48, state::vertex_buffers as *const ()),     // 0x180
    (50, state::targets as *const ()),            // 0x190
    (51, clear_dsv as *const ()),                 // 0x198
    (52, clear_rtv as *const ()),                 // 0x1a0
    (59, execute_indirect as *const ()),          // 0x1d8 indirect
    (60, copy_memory as *const ()),               // 0x1e0
    (68, ignored_state as *const ()),             // 0x220 depth bounds
    (69, write32 as *const ()),                   // 0x228
    (70, write64 as *const ()),                   // 0x230
    (71, wait_value32 as *const ()),              // 0x238, 32 bits
    (72, wait_value64 as *const ()),              // 0x240, 64 bits
    (73, ignored_state as *const ()),             // 0x248 pixel shader depth order
    (83, copy_texture_region_x as *const ()),     // 0x298
    (84, copy_resource_x as *const ()),           // 0x2a0
    (124, ignored_state as *const ()),            // 0x3e0 shading rate
    (127, state::dispatch_mesh as *const ()),     // 0x3f8 mesh dispatch
];
/// The rest of [`METHODS`], kept apart only to stay readable.
const MORE_METHODS: [(usize, *const ()); 12] = [
    (53, state::clear_unordered_uint as *const ()), // 0x1a8
    (54, state::clear_unordered_float as *const ()), // 0x1b0
    (55, ignored_state as *const ()),               // 0x1b8 DiscardResource
    (28, query_mark as *const ()),                  // 0xe0 BeginQuery
    (29, query_mark as *const ()),                  // 0xe8 EndQuery
    (30, resolve_queries as *const ()),             // 0xf0
    (78, dispatch_x as *const ()),                  // 0x270
    (98, state::dispatch_mesh_x as *const ()),      // 0x310
    (99, driver_hint as *const ()),                 // 0x318
    // Pipeline syncs at the top and bottom of the pipe, 0x408 and 0x410.
    (129, sync as *const ()),
    (130, sync as *const ()),
    (137, reset_x as *const ()), // 0x448
];

/// Newer titles' lists have two more methods in the console part of the
/// base list, after the clears (0x198/0x1a0 as before) and before
/// ExecuteIndirect, which moved from 0x1d8 to 0x1e8: every slot from 0x1d8
/// on is two later (taken here as starting exactly at 0x1d8). Inferred from
/// The title's call shapes: ExecuteIndirect 0x1e8, bottom-of-pipe
/// writes 0x238/0x240, waits 0x248/0x250, depth bounds 0x230, shading rate
/// 0x3f0/0x400, syncs 0x418/0x420, ResetX 0x458 (asserts on failure).
const fn newer_slot(slot: usize) -> usize {
    if slot >= 59 { slot + 2 } else { slot }
}

/// Methods only newer titles' lists have. 0x490: the enhanced barrier
/// `(group count, groups)`, with 16-byte groups `(type, count, barriers)`
/// and 40-byte buffer barriers (title+0x95e0 builds them). 0x470 `(u64)`,
/// called from the title's state flush with its result unused.
/// shortcut: 0x470's purpose is unknown; ignored until a title shows it
/// matters.
const NEWER_METHODS: [(usize, *const ()); 3] = [
    (142, ignored_state as *const ()),
    (146, barrier_groups as *const ()),
    (148, allocate_upload as *const ()),
];

const fn list_table(newer: bool) -> [*const (); 160] {
    let mut f = object::d3d12_object(object::missing_table::<LIST, 160>());
    let mut i = 0;
    while i < METHODS.len() + MORE_METHODS.len() {
        let (slot, method) = if i < METHODS.len() {
            METHODS[i]
        } else {
            MORE_METHODS[i - METHODS.len()]
        };
        f[if newer { newer_slot(slot) } else { slot }] = method;
        i += 1;
    }
    let mut i = 0;
    while newer && i < NEWER_METHODS.len() {
        f[NEWER_METHODS[i].0] = NEWER_METHODS[i].1;
        i += 1;
    }
    f
}

/// Every slot up to the limit exists and logs, for the methods newer
/// titles add.
static LIST_FUNCTIONS: Table<160> = Table(list_table(false));
static NEWER_LIST_FUNCTIONS: Table<160> = Table(list_table(true));

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::object::slot;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tracing::{Event, Metadata, Subscriber, span};

    struct PipelineBinds(Arc<AtomicUsize>);

    impl Subscriber for PipelineBinds {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            metadata.is_event()
                && metadata.target() == "victory_gpu::pipeline"
                && metadata.fields().field("pipeline").is_some()
                && metadata.fields().field("frame").is_some()
        }

        fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
            unreachable!()
        }

        fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
        fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
        fn enter(&self, _: &span::Id) {}
        fn exit(&self, _: &span::Id) {}

        fn event(&self, event: &Event<'_>) {
            if self.enabled(event.metadata()) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    #[test]
    fn lists_bind_the_initial_pipeline_on_creation() {
        use crate::pipeline::{ComputeHead, create_compute};

        // A synthetic compute description matching the public ABI.
        #[repr(C)]
        struct ComputeDesc {
            root: This,
            code: *const u8,
            size: usize,
        }

        let null = std::ptr::null();
        let mut allocator = null;
        assert_eq!(
            create_allocator(null, 0, &ALLOCATOR_IIDS[0], &mut allocator),
            S_OK
        );
        let desc = ListDesc {
            kind: 0,
            flags: 0,
            nodes: 0,
            barrier_batch: 0,
        };
        let bytes = [0xa5, 0xb6, 0xc7];
        let compute = ComputeDesc {
            root: null,
            code: bytes.as_ptr(),
            size: bytes.len(),
        };
        let compute = std::ptr::from_ref(&compute).cast::<ComputeHead>();
        let release = |o: This| slot::<extern "system" fn(This) -> u32>(o, 0x10)(o);
        let binds = Arc::new(AtomicUsize::new(0));
        let subscriber = tracing::Dispatch::new(PipelineBinds(binds.clone()));

        tracing::dispatcher::with_default(&subscriber, || {
            for console in [false, true] {
                let create = |pipeline, out| {
                    if console {
                        create_list_x(null, &desc, allocator, pipeline, &LIST_IIDS[1], out)
                    } else {
                        create_list(null, 0, 0, allocator, pipeline, &LIST_IIDS[1], out)
                    }
                };
                let mut pipeline = null;
                let mut list = null;
                assert_eq!(
                    create_compute(null, compute, &PAGEABLE_IIDS[0], &mut pipeline),
                    S_OK
                );
                let before = binds.load(Ordering::Relaxed);

                assert_eq!(create(null, &mut list), S_OK);
                assert_eq!(binds.load(Ordering::Relaxed), before);
                assert_eq!(release(list), 0);

                assert_eq!(create(pipeline, &mut list), S_OK);
                assert_eq!(binds.load(Ordering::Relaxed), before + 1);
                assert_eq!(release(list), 0);
                assert_eq!(release(pipeline), 0);
            }
        });
        assert_eq!(release(allocator), 0);
    }

    /// An open list and its allocator.
    fn open_list() -> (This, This) {
        let null = std::ptr::null();
        let (mut allocator, mut list) = (null, null);
        assert_eq!(
            create_allocator(null, 0, &ALLOCATOR_IIDS[0], &mut allocator),
            S_OK
        );
        let hr = create_list(null, 0, 0, allocator, null, &LIST_IIDS[1], &mut list);
        assert_eq!(hr, S_OK);
        (list, allocator)
    }

    /// A dispatch counted in threads runs the groups that cover them: 1606
    /// threads in groups of 64 are 26 groups, not 1606.
    #[test]
    fn thread_counts_become_the_groups_that_cover_them() {
        assert_eq!(thread_groups([1606, 1, 1], [64, 1, 1]), [26, 1, 1]);
        assert_eq!(thread_groups([1, 1, 1], [64, 1, 1]), [1, 1, 1]);
        assert_eq!(thread_groups([64, 9, 2], [64, 4, 1]), [1, 3, 2]);
        assert_eq!(thread_groups([0, 1, 1], [32, 1, 1]), [0, 1, 1]);
        assert_eq!(thread_groups([5, 1, 1], [0, 1, 1]), [5, 1, 1], "a group size of 0 counts as 1");
    }

    /// Only a dispatch whose last group is not whole needs the pipeline that
    /// leaves the threads past its counts out.
    #[test]
    fn a_part_group_is_one_the_counts_end_inside() {
        assert!(part_group([1606, 1, 1], [64, 1, 1]));
        assert!(part_group([1, 1, 1], [64, 1, 1]));
        assert!(part_group([64, 9, 2], [64, 4, 1]), "y ends inside its third group");
        assert!(!part_group([128, 8, 2], [64, 4, 1]));
        assert!(!part_group([0, 1, 1], [32, 1, 1]), "no thread, no group");
    }

    /// The title's pipeline syncs (top and bottom of the pipe) order shader
    /// writes: each records a barrier, so a dispatch after one cannot run
    /// beside the dispatch before it.
    #[cfg(windows)]
    #[test]
    fn pipeline_syncs_order_shader_writes() {
        if crate::host::host().is_none() {
            println!("skipped: no host GPU");
            return;
        }
        let (list, allocator) = open_list();
        let host = host_list(list).unwrap();
        assert_eq!(host.write_orders(), 0);
        for slot in [129, 130] {
            let method = list_table(false)[slot];
            assert_eq!(method, sync as *const ());
            // SAFETY: the method's own signature.
            let sync: extern "system" fn(This, u32, u32, u64, u64) = unsafe { std::mem::transmute(method) };
            sync(list, 0, 0, 0, 0);
        }
        assert_eq!(host.write_orders(), 2);
        for o in [list, allocator] {
            slot::<extern "system" fn(This) -> u32>(o, 0x10)(o);
        }
    }

    /// Barriers on a texture whose host copy lacks unordered access and
    /// rendering: no unordered access barrier, and transitions to those
    /// states leave those states out.
    #[cfg(windows)]
    #[test]
    fn barriers_respect_the_uses_the_host_copy_has() {
        use crate::resource::tests as made;
        if crate::host::host().is_none() {
            return; // no host GPU here
        }
        const UNORDERED: u32 = 0x8;
        const TARGET: u32 = 0x4;
        for (flags, uses) in [(0, 0), (1, TARGET), (4, UNORDERED), (5, TARGET | UNORDERED)] {
            let desc = made::flagged(made::texture(16, 8, 28, 1), flags);
            let image = made::committed(&desc, COPY_DEST);
            let (list, allocator) = open_list();
            let host = host_list(list).unwrap();
            let uav = Barrier { first: image, ..UAV_BARRIER };
            assert_eq!(host_barrier(host, &uav).is_some(), uses & UNORDERED != 0);
            assert!(host_barrier(host, &UAV_BARRIER).is_some());
            ensure_state(host, image, COPY_DEST);
            for state in [TARGET, COPY_SOURCE, UNORDERED] {
                let to = Barrier {
                    kind: 0,
                    flags: 0,
                    first: image,
                    second: 0xffff_ffff,
                    last: u64::from(state),
                };
                let made = host_barrier(host, &to).unwrap();
                let legal = if state == COPY_SOURCE { state } else { state & uses };
                assert_eq!(made.last, u64::from(legal), "flags {flags} state {state:#x}");
            }
            for o in [list, allocator, image] {
                slot::<extern "system" fn(This) -> u32>(o, 0x10)(o);
            }
        }
    }

    /// A box of a texture, filled from a buffer, read back into another: its
    /// rows arrive where the footprint says, nothing between them changes,
    /// and all of it is there once the list has run. Then a whole subresource.
    #[cfg(windows)]
    #[test]
    fn textures_are_read_back_into_buffers() {
        use crate::resource::{PlacedFootprint, buffer_bytes, tests as made};
        if crate::host::host().is_none() {
            return; // no host GPU here
        }
        let image = made::committed(&made::texture(16, 8, 28, 1), COPY_DEST);
        let source = made::committed(&made::buffer(4096), 0);
        let target = made::committed(&made::buffer(8192), 0);
        // SAFETY: the buffers hold this many bytes.
        let bytes = |b: This, n: usize| unsafe {
            std::slice::from_raw_parts_mut(buffer_bytes(b).unwrap().0, n)
        };
        for (i, b) in bytes(source, 4096).iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        bytes(target, 8192).fill(0xee);
        let footprint = |offset| PlacedFootprint {
            offset,
            format: 28,
            width: 16,
            height: 8,
            depth: 1,
            row_pitch: 256,
        };
        let buffer_at = |resource, offset| CopyLocation {
            resource,
            kind: 1,
            footprint: footprint(offset),
        };
        let texture = CopyLocation { resource: image, kind: 0, footprint: footprint(0) };
        let (list, allocator) = open_list();
        let null = std::ptr::null();
        let (from, part, all) =
            (buffer_at(source, 0), buffer_at(target, 512), buffer_at(target, 4096));
        copy_texture_region(list, &texture, 0, 0, 0, &from, null);
        // Columns 4 to 12 of rows 2 to 5, to column 1 of row 3.
        copy_texture_region(list, &part, 1, 3, 0, &texture, &[4, 2, 0, 12, 5, 1]);
        copy_texture_region(list, &all, 0, 0, 0, &texture, null);
        submit(list);

        let mut expected = vec![0xee; 8192];
        for y in 0..3 {
            let (to, from) = (512 + (3 + y) * 256 + 4, (2 + y) * 256 + 16);
            expected[to..to + 32].copy_from_slice(&bytes(source, 4096)[from..from + 32]);
        }
        for y in 0..8 {
            let (to, from) = (4096 + y * 256, y * 256);
            expected[to..to + 64].copy_from_slice(&bytes(source, 4096)[from..from + 64]);
        }
        assert!(bytes(target, 8192) == expected);
        for o in [list, allocator, image, source, target] {
            slot::<extern "system" fn(This) -> u32>(o, 0x10)(o);
        }
    }

    /// What a host copy writes into a texture is kept level by level, from
    /// when its list is submitted. A 16x8 texture of two levels the title
    /// fills, a copy of another value into its small level only:
    /// - a list recorded after the copy's but submitted before it reads the
    ///   memory in both levels (on the console the copy has not run yet);
    /// - after the copy's list ran and the memory changed, the large level
    ///   follows the memory (a texture streamed bigger) and the small one
    ///   holds the copy.
    #[cfg(windows)]
    #[test]
    fn a_host_copy_into_one_level_keeps_that_level_once_submitted() {
        use crate::resource::{PlacedFootprint, buffer_bytes, tests as made};
        if crate::host::host().is_none() {
            return; // no host GPU here
        }
        const COPIED: u8 = 0xc0;
        let image = made::committed(&made::texture(16, 8, 28, 2), COPY_DEST);
        let source = made::committed(&made::buffer(4096), 0);
        let targets = [made::committed(&made::buffer(8192), 0), made::committed(&made::buffer(8192), 0)];
        // SAFETY: the buffers hold this many bytes.
        let bytes = |b: This, n: usize| unsafe { std::slice::from_raw_parts_mut(buffer_bytes(b).unwrap().0, n) };
        bytes(source, 4096).fill(COPIED);
        let footprint = |offset, width, height| PlacedFootprint {
            offset,
            format: 28,
            width,
            height,
            depth: 1,
            row_pitch: 256,
        };
        // Level 0 at byte 0 of a target, level 1 at byte 4096.
        let level = |sub: u64| CopyLocation { resource: image, kind: 0, footprint: footprint(sub, 16 >> sub, 8 >> sub) };
        let at = |resource, offset, sub: u32| CopyLocation { resource, kind: 1, footprint: footprint(offset, 16 >> sub, 8 >> sub) };
        let null = std::ptr::null();
        let read_back = |list, target| {
            copy_texture_region(list, &at(target, 0, 0), 0, 0, 0, &level(0), null);
            copy_texture_region(list, &at(target, 4096, 1), 0, 0, 0, &level(1), null);
        };
        // The bytes of the two levels in a target.
        let levels = |target| {
            let b = bytes(target, 8192);
            let rows = |from: usize, w: usize, h: usize| (0..h).flat_map(|y| b[from + y * 256..][..w * 4].to_vec()).collect::<Vec<u8>>();
            (rows(0, 16, 8), rows(4096, 8, 4))
        };

        made::committed_memory(image).fill(0x11);
        let (copy, copy_allocator) = open_list();
        copy_texture_region(copy, &level(1), 0, 0, 0, &at(source, 0, 1), null);
        let (first, first_allocator) = open_list();
        read_back(first, targets[0]);
        submit(first);
        let (large, small) = levels(targets[0]);
        assert!(large.iter().all(|&b| b == 0x11), "before the copy ran, level 0: {:x?}", &large[..8]);
        assert!(small.iter().all(|&b| b == 0x11), "before the copy ran, level 1: {:x?}", &small[..8]);

        submit(copy);
        made::committed_memory(image).fill(0x22);
        let (second, second_allocator) = open_list();
        read_back(second, targets[1]);
        submit(second);
        let (large, small) = levels(targets[1]);
        assert!(large.iter().all(|&b| b == 0x22), "after the copy, level 0 from memory: {:x?}", &large[..8]);
        assert!(small.iter().all(|&b| b == COPIED), "after the copy, level 1 copied: {:x?}", &small[..8]);

        for o in [copy, copy_allocator, first, first_allocator, second, second_allocator, image, source] {
            slot::<extern "system" fn(This) -> u32>(o, 0x10)(o);
        }
        for o in targets {
            slot::<extern "system" fn(This) -> u32>(o, 0x10)(o);
        }
    }

    /// Closes a list and runs it.
    #[cfg(windows)]
    fn submit(list: This) {
        let close = slot::<extern "system" fn(This) -> HRESULT>(list, 0x48);
        assert_eq!(close(list), S_OK);
        let mut queue = std::ptr::null();
        let desc = [0u32; 4];
        crate::queue::create(queue, desc.as_ptr().cast(), &QUEUE_IID, &mut queue);
        slot::<extern "system" fn(This, u32, *const This)>(queue, 0x50)(queue, 1, &list);
        slot::<extern "system" fn(This) -> u32>(queue, 0x10)(queue);
    }

    /// Read-back of shapes other than a plain 2D box: a compressed texture's
    /// inner box and its edge, mips smaller than a block (with a box and
    /// without), and a box of a 3D texture.
    #[cfg(windows)]
    #[test]
    fn compressed_mips_and_volumes_are_read_back() {
        use crate::resource::{PlacedFootprint, buffer_bytes, tests as made};
        if crate::host::host().is_none() {
            return; // no host GPU here
        }
        const BC1: u32 = 71;
        struct Case {
            sub: u64,
            /// Footprint, in texels.
            footprint: [u32; 3],
            at: [u32; 3],
            source_box: Option<[u32; 6]>,
            /// First byte in a row, row and slice, and their counts: source,
            /// then target.
            from: [usize; 3],
            to: [usize; 3],
            count: [usize; 3],
        }
        let bc = |sub, n, at, source_box, from, to, count| Case {
            sub,
            footprint: [n, n, 1],
            at,
            source_box,
            from,
            to,
            count,
        };
        let cases = [
            // BC1 20x20 (mip 1 is 10x10, mip 3 is 2x2, mip 4 is 1x1).
            bc(0, 20, [4, 8, 0], Some([8, 4, 0, 16, 12, 1]), [16, 1, 0], [8, 2, 0], [16, 2, 1]),
            bc(1, 12, [0; 3], Some([4, 4, 0, 10, 10, 1]), [8, 1, 0], [0; 3], [16, 2, 1]),
            bc(3, 4, [0; 3], Some([0, 0, 0, 2, 2, 1]), [0; 3], [0; 3], [8, 1, 1]),
            bc(4, 4, [0; 3], None, [0; 3], [0; 3], [8, 1, 1]),
            // RGBA 8x8x4.
            Case {
                sub: 0,
                footprint: [8, 8, 4],
                at: [1, 2, 1],
                source_box: Some([2, 3, 1, 6, 5, 3]),
                from: [8, 3, 1],
                to: [4, 2, 1],
                count: [16, 2, 2],
            },
        ];
        for (n, case) in cases.iter().enumerate() {
            let volume = case.footprint[2] > 1;
            let format = if volume { 28 } else { BC1 };
            let mut desc = made::texture(20, 20, BC1, 5);
            if volume {
                desc = made::volume(8, 8, 4, 28);
            }
            let image = made::committed(&desc, COPY_DEST);
            let source = made::committed(&made::buffer(16384), 0);
            let target = made::committed(&made::buffer(16384), 0);
            // SAFETY: the buffers hold this many bytes.
            let bytes = |b: This| unsafe {
                std::slice::from_raw_parts_mut(buffer_bytes(b).unwrap().0, 16384)
            };
            for (i, b) in bytes(source).iter_mut().enumerate() {
                *b = (i % 251) as u8;
            }
            bytes(target).fill(0xee);
            let [width, height, depth] = case.footprint;
            let footprint =
                PlacedFootprint { offset: 0, format, width, height, depth, row_pitch: 256 };
            let buffer_at = |resource| CopyLocation { resource, kind: 1, footprint };
            let texture = CopyLocation {
                resource: image,
                kind: 0,
                footprint: PlacedFootprint { offset: case.sub, ..footprint },
            };
            let (list, allocator) = open_list();
            let null = std::ptr::null();
            copy_texture_region(list, &texture, 0, 0, 0, &buffer_at(source), null);
            let source_box = case.source_box.as_ref().map_or(null, std::ptr::from_ref);
            let [x, y, z] = case.at;
            copy_texture_region(list, &buffer_at(target), x, y, z, &texture, source_box);
            submit(list);
            let lines = (if volume { height } else { height / 4 }) as usize;
            let mut expected = vec![0xee; 16384];
            for z in 0..case.count[2] {
                for y in 0..case.count[1] {
                    let at = |p: [usize; 3]| ((p[2] + z) * lines + p[1] + y) * 256 + p[0];
                    let (from, to) = (at(case.from), at(case.to));
                    expected[to..to + case.count[0]]
                        .copy_from_slice(&bytes(source)[from..from + case.count[0]]);
                }
            }
            assert!(bytes(target) == expected, "case {n}");
            for o in [list, allocator, image, source, target] {
                slot::<extern "system" fn(This) -> u32>(o, 0x10)(o);
            }
        }
        // SAFETY: a plain query.
        assert!(unsafe { crate::host::host().unwrap().device.GetDeviceRemovedReason() }.is_ok());
    }

    /// Part of a depth texture, which the host only copies whole.
    #[cfg(windows)]
    #[test]
    fn part_of_a_depth_texture_is_read_back() {
        use crate::resource::{PlacedFootprint, buffer_bytes, tests as made};
        if crate::host::host().is_none() {
            return; // no host GPU here
        }
        let image = made::committed(&made::flagged(made::texture(16, 8, 55, 1), 2), 0x10);
        let target = made::committed(&made::buffer(4096), 0);
        // SAFETY: the buffer holds this many bytes.
        let bytes =
            unsafe { std::slice::from_raw_parts_mut(buffer_bytes(target).unwrap().0, 4096) };
        bytes.fill(0xee);
        let footprint =
            PlacedFootprint { offset: 0, format: 55, width: 16, height: 8, depth: 1, row_pitch: 256 };
        let texture = CopyLocation { resource: image, kind: 0, footprint };
        let buffer = CopyLocation { resource: target, kind: 1, footprint };
        let mut record = [0u64; 16];
        let handle = record.as_mut_ptr() as u64;
        crate::descriptor::create_dsv(std::ptr::null(), image, std::ptr::null(), handle);
        let (list, allocator) = open_list();
        clear_dsv(list, handle, 1, 1.0, 0, 0, std::ptr::null());
        copy_texture_region(list, &buffer, 0, 1, 0, &texture, &[4, 2, 0, 8, 4, 1]);
        submit(list);
        let mut expected = vec![0xee; 4096];
        for y in 1..3 {
            expected[y * 256..y * 256 + 8].fill(0xff);
        }
        assert!(*bytes == expected[..]);
        for o in [list, allocator, image, target] {
            slot::<extern "system" fn(This) -> u32>(o, 0x10)(o);
        }
    }

    #[cfg(windows)]
    const QUEUE_IID: Iid = crate::object::guid(
        0x0ec870a6,
        0x5d7e,
        0x4c22,
        [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed],
    );

    /// Clears `image` as a render target, in a list that is not submitted.
    #[cfg(windows)]
    pub(crate) fn clear(image: This) {
        let mut record = [0u64; 16];
        let handle = record.as_mut_ptr() as u64;
        crate::descriptor::create_rtv(std::ptr::null(), image, std::ptr::null(), handle);
        let (list, allocator) = open_list();
        clear_rtv(list, handle, &[0.0; 4], 0, std::ptr::null());
        let close = slot::<extern "system" fn(This) -> HRESULT>(list, 0x48);
        assert_eq!(close(list), S_OK);
        for o in [list, allocator] {
            slot::<extern "system" fn(This) -> u32>(o, 0x10)(o);
        }
    }

    /// ClearUnorderedAccessViewUint/Float and DiscardResource come before
    /// the methods newer lists insert: the AMD upscaler calls them there.
    #[test]
    fn unordered_access_clears_have_the_same_slots_in_both_layouts() {
        for table in [&LIST_FUNCTIONS, &NEWER_LIST_FUNCTIONS] {
            assert_eq!(table.0[0x1a8 / 8], state::clear_unordered_uint as *const ());
            assert_eq!(
                table.0[0x1b0 / 8],
                state::clear_unordered_float as *const ()
            );
            assert_eq!(table.0[0x1b8 / 8], ignored_state as *const ());
        }
    }

    #[test]
    fn every_inline_command_falls_back_to_the_table() {
        let null = std::ptr::null();
        let mut allocator = null;
        assert_eq!(
            create_allocator(null, 0, &ALLOCATOR_IIDS[0], &mut allocator),
            S_OK
        );
        let mut list = null;
        let hr = create_list(null, 0, 0, allocator, null, &LIST_IIDS[1], &mut list);
        assert_eq!(hr, S_OK);
        // What the title's inline draw checks: put < draw limit.
        // SAFETY: the list is 0x560 bytes.
        let (put, draw_limit, api_limit) = unsafe {
            let at = |o: usize| list.cast::<u8>().add(o).cast::<u64>().read();
            (at(0x18), at(0x28), at(0x30))
        };
        assert!(put >= draw_limit && put >= api_limit);
        // The console's ID3D12GraphicsCommandList6, as the title asks.
        let mut same = null;
        assert_eq!(list_query(list, &LIST_IIDS[7], &mut same), S_OK);
        assert_eq!(same, list);
        assert_eq!(slot::<extern "system" fn(This) -> u32>(list, 0x10)(list), 1);
        assert_eq!(slot::<extern "system" fn(This) -> u32>(list, 0x40)(list), 0);
        assert_eq!(
            slot::<extern "system" fn(This) -> HRESULT>(list, 0x48)(list),
            S_OK
        );
        // List-owned upload memory: aligned, writable, below 2^40 (where
        // shaders find title memory), gone at reset.
        let p = allocate_upload(list, 40, 0x100);
        assert!(!p.is_null() && (p as usize).is_multiple_of(0x100));
        #[cfg(windows)]
        assert!((1 << 32..1 << 40).contains(&(p as usize)), "{p:p}");
        // SAFETY: 40 bytes were handed out.
        unsafe { p.write_bytes(0xab, 40) };
        assert!(allocate_upload(list, 8, 0x30).is_null(), "not a power of two");
        assert_eq!(reset(list, allocator, null), S_OK);
        // SAFETY: the list is ours.
        assert!(unsafe { &(*list.cast::<List>()).uploads }.lock().unwrap().is_empty());
        let release = |o: This| slot::<extern "system" fn(This) -> u32>(o, 0x10)(o);
        assert_eq!(release(list), 0);
        assert_eq!(release(allocator), 0);
    }

    /// An offset near `u64::MAX` must not overflow and write outside the
    /// query destination buffer.
    #[test]
    fn resolve_queries_rejects_overflowing_offset() {
        let null = std::ptr::null();
        let mut allocator = null;
        assert_eq!(
            create_allocator(null, 0, &ALLOCATOR_IIDS[0], &mut allocator),
            S_OK
        );
        let mut list = null;
        assert_eq!(
            create_list(null, 0, 0, allocator, null, &LIST_IIDS[1], &mut list),
            S_OK
        );
        let buffer = crate::resource::test_buffer(64);
        // `offset + count * 8` must not overflow (panic in debug, wrap in release).
        resolve_queries(list, null, 0, 0, 2, buffer, u64::MAX - 8);
        let release = |o: This| slot::<extern "system" fn(This) -> u32>(o, 0x10)(o);
        for object in [buffer, list, allocator] {
            assert_eq!(release(object), 0);
        }
    }
}
