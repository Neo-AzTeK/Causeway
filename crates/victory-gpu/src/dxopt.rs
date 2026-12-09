//! `VICTORY_DXOPT=<path of dxcompiler.dll>`: each translated program runs
//! through the compiler's optimizer (LLVM passes over the DXIL) before it
//! makes a pipeline, to measure what the driver's own compiler leaves.
//! Off unless set; a program the optimizer refuses keeps its translation.

use windows::Win32::Graphics::Direct3D::Dxc::{
    CLSID_DxcOptimizer, CLSID_DxcUtils, DXC_CP, DxcCreateInstanceProc, IDxcBlob, IDxcBlobEncoding, IDxcOptimizer,
    IDxcUtils,
};
use windows::core::{GUID, Interface, PCWSTR};

/// The passes, in order: the usual scalar clean-up, twice.
const PASSES: &[&str] = &[
    "-mem2reg",
    "-instcombine",
    "-gvn",
    "-licm",
    "-simplifycfg",
    "-dce",
    "-instcombine",
    "-gvn",
    "-dce",
];

struct Dxc(DxcCreateInstanceProc);
// SAFETY: a function pointer into a library loaded for good.
unsafe impl Send for Dxc {}
// SAFETY: as above.
unsafe impl Sync for Dxc {}

/// The library's `DxcCreateInstance`, once loaded from `VICTORY_DXOPT`.
fn create() -> Option<&'static Dxc> {
    static DXC: std::sync::OnceLock<Option<Dxc>> = std::sync::OnceLock::new();
    DXC.get_or_init(|| {
        let path = std::env::var("VICTORY_DXOPT").ok().filter(|p| !p.is_empty() && p != "0")?;
        let wide: Vec<u16> = path.encode_utf16().chain([0]).collect();
        // SAFETY: a NUL-terminated path; the library stays loaded.
        let module = unsafe { windows::Win32::System::LibraryLoader::LoadLibraryW(PCWSTR(wide.as_ptr())) };
        let Ok(module) = module else {
            tracing::warn!(path, "VICTORY_DXOPT: the compiler library did not load");
            return None;
        };
        // SAFETY: a loaded module and a NUL-terminated name.
        let proc = unsafe { windows::Win32::System::LibraryLoader::GetProcAddress(module, windows::core::s!("DxcCreateInstance")) }?;
        tracing::info!(path, "VICTORY_DXOPT: translated programs run through the compiler's optimizer");
        // SAFETY: the library's exported `DxcCreateInstance`.
        Some(Dxc(Some(unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut core::ffi::c_void) -> windows::core::HRESULT>(proc) })))
    })
    .as_ref()
}

fn instance<T: Interface>(dxc: &Dxc, class: &GUID) -> Option<T> {
    let f = dxc.0?;
    let mut out = std::ptr::null_mut();
    // SAFETY: the library's factory, a class it makes and an interface id.
    unsafe { f(class, &T::IID, &mut out) }.ok().ok()?;
    // SAFETY: an owned reference of the asked interface.
    Some(unsafe { T::from_raw(out) })
}

/// `container` with its program optimized, when `VICTORY_DXOPT` is set and
/// the optimizer takes it.
pub(crate) fn optimized(container: &[u8]) -> Option<Vec<u8>> {
    let dxc = create()?;
    let utils: IDxcUtils = instance(dxc, &CLSID_DxcUtils)?;
    let optimizer: IDxcOptimizer = instance(dxc, &CLSID_DxcOptimizer)?;
    // SAFETY: a blob over our bytes, used before they go.
    let blob = unsafe { utils.CreateBlob(container.as_ptr().cast(), container.len() as u32, DXC_CP(0)) }.ok()?;
    let wide: Vec<Vec<u16>> = PASSES.iter().map(|p| p.encode_utf16().chain([0]).collect()).collect();
    let options: Vec<PCWSTR> = wide.iter().map(|w| PCWSTR(w.as_ptr())).collect();
    let mut module: Option<IDxcBlob> = None;
    let mut text: Option<IDxcBlobEncoding> = None;
    // SAFETY: a live blob and NUL-terminated options.
    unsafe { optimizer.RunOptimizer(&blob, &options, &mut module, Some(&mut text)) }.ok()?;
    let module = module?;
    // SAFETY: the blob's own bytes while it lives.
    let bitcode = unsafe { std::slice::from_raw_parts(module.GetBufferPointer().cast::<u8>(), module.GetBufferSize()) };
    victory_shader::emit::with_bitcode(container, bitcode)
}

#[cfg(test)]
mod tests {
    /// By hand: `VICTORY_DXOPT=<dll> VICTORY_DXOPT_PROBE=<container file>`.
    #[test]
    #[ignore = "needs the compiler library and a translated program on disk"]
    fn a_translated_program_comes_back_smaller() {
        let path = std::env::var("VICTORY_DXOPT_PROBE").expect("VICTORY_DXOPT_PROBE");
        let container = std::fs::read(path).unwrap();
        let out = super::optimized(&container).expect("optimized");
        eprintln!("{} -> {} bytes", container.len(), out.len());
        assert!(out.len() < container.len());
    }
}
