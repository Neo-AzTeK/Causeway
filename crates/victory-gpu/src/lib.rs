//! D3D12.X on host D3D12.
//!
//! D3D12.X records commands from code inlined into the title, which writes
//! packets into the command list while its put pointer is below a limit and
//! calls the list's method otherwise. Our lists keep the limits at zero, so
//! every command arrives here as a call, to be run on host D3D12. The
//! title's GPU addresses are CPU addresses (console memory is unified).
//!
//! [`device`] is the device object titles create, [`dxgi`] its adapter side,
//! [`resource`] heaps and resources, [`fence`] fences, [`queue`] command
//! queues, [`list`] command allocators and lists, [`descriptor`]
//! descriptor heaps, [`root`] root signatures, [`query`] query heaps,
//! [`signature`] command signatures, [`pipeline`] pipeline states,
//! [`frame`] frame pacing, [`object`] what all console graphics objects
//! share, [`console`] which console model the title sees, `external` host
//! libraries recording into title lists. Presentation is in [`queue`] and
//! `host`.

#[cfg(windows)]
pub mod announce;
#[cfg(windows)]
mod bindless;
#[cfg(all(windows, feature = "diagnostics"))]
mod budget;
pub mod caps;
#[cfg(all(windows, feature = "diagnostics"))]
mod capture;
pub mod console;
#[cfg(windows)]
mod copyqueue;
#[cfg(all(windows, feature = "diagnostics"))]
mod copystat;
pub mod descriptor;
#[cfg(windows)]
mod detile;
pub mod device;
#[cfg(windows)]
mod draw;
pub mod dxgi;
#[cfg(windows)]
pub mod external;
pub mod fence;
pub mod frame;
#[cfg(windows)]
mod host;
#[cfg(windows)]
mod indirect;
#[cfg(windows)]
mod inplace;
#[cfg(windows)]
pub mod lazy;
#[cfg(windows)]
pub mod ledger;
#[cfg(all(windows, feature = "diagnostics"))]
mod levels;
pub mod list;
#[cfg(all(windows, feature = "diagnostics"))]
pub mod memclass;
#[cfg(windows)]
mod memory;
mod mesh;
pub mod object;
#[cfg(all(windows, feature = "diagnostics"))]
mod overlapprobe;
pub mod pause;
pub mod pipeline;
#[cfg_attr(not(windows), allow(dead_code))]
mod planes;
#[cfg(windows)]
mod pool;
#[cfg(windows)]
mod primitive;
#[cfg(windows)]
mod pull;
pub mod query;
pub mod queue;
#[cfg(all(windows, feature = "diagnostics"))]
pub mod replay;
pub mod resource;
pub mod root;
mod rootsig;
#[cfg(windows)]
mod safecopy;
#[cfg(windows)]
mod sampler;
#[cfg(windows)]
pub mod shader_cache;
#[cfg(windows)]
mod shadow;
pub mod signature;
#[cfg(windows)]
pub mod store;
mod switch;
#[cfg(windows)]
mod tdr;
#[cfg(windows)]
mod texture;
#[cfg(all(windows, feature = "diagnostics"))]
mod threadcpu;
#[cfg(windows)]
mod tiles;
#[cfg(all(windows, feature = "diagnostics"))]
pub mod trail;
#[cfg(windows)]
mod twin;
pub mod um;
#[cfg(windows)]
mod upload;
pub mod vmm;
pub mod reserved_va;
#[cfg(windows)]
mod vklock;
#[cfg(windows)]
pub mod vk;
#[cfg_attr(not(windows), allow(dead_code))]
mod vram;
#[cfg(all(windows, feature = "diagnostics"))]
mod vramcopy;
#[cfg(windows)]
mod watch;
#[cfg(all(windows, feature = "diagnostics"))]
mod writer;
#[cfg(all(windows, feature = "diagnostics"))]
mod wsfaults;

#[cfg(windows)]
pub use host::on_failure;
#[cfg(windows)]
pub use inplace::{release as title_memory_release, title_memory_section, title_memory_section_holds};

/// Keeps, in `file` (beside the pipeline cache), the title memory ranges of
/// copies shaders were seen writing in system memory, so that a later run
/// makes those copies in video memory (diagnostics builds: `vramcopy`).
#[cfg(windows)]
pub fn use_written_copies(file: std::path::PathBuf) {
    #[cfg(feature = "diagnostics")]
    vramcopy::use_written_list(file);
    #[cfg(not(feature = "diagnostics"))]
    let _ = file;
}

/// Reads title memory at `src` into `dst` without faulting: false if a page
/// of it is not readable (pages disk loads left without bytes are read from
/// their loads).
#[cfg(windows)]
pub fn read_title_memory(src: *const u8, dst: &mut [u8]) -> bool {
    host::read_into(src, dst)
}
#[cfg(windows)]
pub use texture::loaded as title_memory_loaded;
#[cfg(windows)]
pub use watch::{
    Writing as KernelWrite, kernel_will_write, memory_kind, title_memory_aliased,
    title_memory_freed, title_memory_lazy, title_memory_lazy_part, title_memory_lazy_run,
    title_memory_remapped,
};
