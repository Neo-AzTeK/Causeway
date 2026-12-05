//! The console's saved-pipeline device methods: a pipeline made again from
//! what an earlier serialize call kept, its stages given as raw GFX10 code
//! (with metadata), not as shader containers.
//!
//! Slot 0x218 is the compute one: the title's code falls back to device
//! method 0x1f0 (a compute create from the container) when it fails. Slot
//! 0x1c8 is the graphics one; the title calls it for each entry of a list
//! it preloads into a table of pipelines, and goes on to the next entry on
//! failure; its graphics create looks in that table first and makes a
//! pipeline it lacks from a stream (device method 0x2b0). So nothing is
//! lost when these fail: the pipelines are made from containers instead.
//!
//! shortcut: both fail with `E_NOTIMPL`. The code alone cannot be
//! translated: where the root parameters arrive and what the code reads are
//! in the packet and metadata, whose layouts are not known.
//! `VICTORY_PROBE_DESERIALIZE` (diagnostics, [`probe`]) counts the calls
//! and compares the saved code with the containers the title creates
//! instead.

use crate::object::{E_NOTIMPL, HRESULT, Iid, This};

/// One stage: its code and that code's metadata.
#[repr(C)]
pub(crate) struct SavedStage {
    code: *const u8,
    size: usize,
    metadata: *const u8,
    metadata_size: usize,
}

/// What both descriptions start with: root signature, pipeline packet and
/// pipeline metadata; the stages follow.
#[repr(C)]
pub(crate) struct SavedHead {
    root_signature: *const u8,
    packet: *const u8,
    packet_size: usize,
    metadata: *const u8,
    metadata_size: usize,
}

/// The graphics description: pixel, vertex, geometry, export, hull, local
/// and fetch stages, in that order.
#[repr(C)]
pub(crate) struct SavedGraphics {
    head: SavedHead,
    stages: [SavedStage; 7],
}

#[repr(C)]
pub(crate) struct SavedCompute {
    head: SavedHead,
    stage: SavedStage,
}

/// Device method 0x1c8.
pub(crate) extern "system" fn graphics(
    _: This,
    desc: *const SavedGraphics,
    _: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    #[cfg(all(windows, feature = "diagnostics"))]
    if let Some(desc) = unsafe { desc.as_ref() } {
        probe::asked(probe::GRAPHICS, &desc.head, &desc.stages);
    }
    #[cfg(not(all(windows, feature = "diagnostics")))]
    let _ = desc;
    fail(out)
}

/// Device method 0x218.
pub(crate) extern "system" fn compute(
    _: This,
    desc: *const SavedCompute,
    _: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    #[cfg(all(windows, feature = "diagnostics"))]
    if let Some(desc) = unsafe { desc.as_ref() } {
        probe::asked(
            probe::COMPUTE,
            &desc.head,
            std::slice::from_ref(&desc.stage),
        );
    }
    #[cfg(not(all(windows, feature = "diagnostics")))]
    let _ = desc;
    fail(out)
}

fn fail(out: *mut This) -> HRESULT {
    if !out.is_null() {
        // SAFETY: the title passes where the pipeline goes.
        unsafe { out.write(std::ptr::null()) };
    }
    E_NOTIMPL
}

/// `VICTORY_PROBE_DESERIALIZE=1` or `=<dir>`: calls counted by kind. The
/// title follows a failed compute call with a compute create from the
/// container on the same thread; each such pair compares the saved code with
/// the container's native code (same size, identical, dwords equal). With a
/// folder, the first [`KEPT`] calls of each kind are written there (packet,
/// metadata, each stage's code and metadata) and, for compute, the container
/// that followed. Derived from the title: keep the folder outside the
/// repository.
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) mod probe {
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock};

    use super::{SavedHead, SavedStage};

    pub(crate) const GRAPHICS: usize = 0;
    pub(crate) const COMPUTE: usize = 1;
    const KINDS: [&str; 2] = ["graphics", "compute"];
    const KEPT: u64 = 4;
    /// Larger pieces are taken as a bad description, not read.
    const MAX_PIECE: usize = 16 << 20;

    #[derive(Default)]
    struct State {
        calls: [u64; 2],
        /// Compute calls followed by a compute create on their thread.
        pairs: u64,
        same_size: u64,
        identical: u64,
        /// Over the pairs of the same size.
        equal_dwords: u64,
        dwords: u64,
        /// Pairs whose container has no native compute program.
        no_program: u64,
    }

    static STATE: Mutex<State> = Mutex::new(State {
        calls: [0; 2],
        pairs: 0,
        same_size: 0,
        identical: 0,
        equal_dwords: 0,
        dwords: 0,
        no_program: 0,
    });

    thread_local! {
        /// This thread's last compute call: its number and its code.
        static LAST: RefCell<Option<(u64, Vec<u8>)>> = const { RefCell::new(None) };
    }

    /// On, and the folder for the kept calls if one was given.
    fn on() -> Option<&'static Option<PathBuf>> {
        static ON: OnceLock<Option<Option<PathBuf>>> = OnceLock::new();
        ON.get_or_init(|| match std::env::var("VICTORY_PROBE_DESERIALIZE") {
            Ok(v) if v == "1" => Some(None),
            Ok(v) if !v.is_empty() && v != "0" => Some(Some(PathBuf::from(v))),
            _ => None,
        })
        .as_ref()
    }

    fn state() -> std::sync::MutexGuard<'static, State> {
        STATE.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The `size` bytes at `at`, if there are any and not too many.
    ///
    /// # Safety
    /// `at` must hold `size` bytes when it is not null.
    unsafe fn piece<'a>(at: *const u8, size: usize) -> Option<&'a [u8]> {
        // SAFETY: as the function's.
        (!at.is_null() && size != 0 && size <= MAX_PIECE)
            .then(|| unsafe { std::slice::from_raw_parts(at, size) })
    }

    fn keep(dir: &Option<PathBuf>, name: String, bytes: Option<&[u8]>) {
        if let (Some(dir), Some(bytes)) = (dir, bytes)
            && let Err(e) = std::fs::write(dir.join(&name), bytes)
        {
            tracing::warn!(%name, %e, "saved pipelines (probe): not written");
        }
    }

    /// A call of kind `kind` with this description.
    pub(crate) fn asked(kind: usize, head: &SavedHead, stages: &[SavedStage]) {
        let Some(dir) = on() else {
            return;
        };
        let n = {
            let mut state = state();
            state.calls[kind] += 1;
            state.calls[kind] - 1
        };
        // SAFETY: the title passes each piece with its size.
        let code = |s: &SavedStage| unsafe { piece(s.code, s.size) };
        if kind == COMPUTE {
            let saved = stages.first().and_then(code).map(<[u8]>::to_vec);
            LAST.with(|last| *last.borrow_mut() = saved.map(|c| (n, c)));
        }
        if n >= KEPT {
            return;
        }
        let name = |what: &str| format!("{}-{n}-{what}.bin", KINDS[kind]);
        // SAFETY: as above.
        unsafe {
            keep(dir, name("packet"), piece(head.packet, head.packet_size));
            keep(
                dir,
                name("metadata"),
                piece(head.metadata, head.metadata_size),
            );
            for (i, s) in stages.iter().enumerate() {
                keep(dir, name(&format!("s{i}-code")), code(s));
                keep(
                    dir,
                    name(&format!("s{i}-metadata")),
                    piece(s.metadata, s.metadata_size),
                );
            }
        }
    }

    /// A compute create from `container`: paired with this thread's last
    /// compute call, if one is waiting.
    pub(crate) fn created_compute(container: Option<&[u8]>) {
        let Some(dir) = on() else {
            return;
        };
        let Some((n, saved)) = LAST.with(|last| last.borrow_mut().take()) else {
            return;
        };
        let Some(container) = container else {
            return;
        };
        if n < KEPT {
            keep(dir, format!("compute-{n}-container.bin"), Some(container));
        }
        use victory_shader::{Container, FourCC, HwStage};
        let code = Container::parse(container).ok().and_then(|c| {
            let part = c.part(FourCC::DXIL).or(c.part(FourCC::ACCC))?;
            let programs = victory_shader::native_programs(part.data).ok()?;
            programs
                .into_iter()
                .find(|p| p.stage == HwStage::Cs)
                .map(|p| p.code)
        });
        let mut state = state();
        state.pairs += 1;
        let Some(code) = code else {
            state.no_program += 1;
            return;
        };
        if code.len() == saved.len() {
            state.same_size += 1;
            state.identical += u64::from(code == saved);
            let words = code.chunks(4).zip(saved.chunks(4));
            state.equal_dwords += words.clone().filter(|(a, b)| a == b).count() as u64;
            state.dwords += words.count() as u64;
        }
    }

    /// The report line, once a call was seen.
    pub(crate) fn line() -> Option<String> {
        on()?;
        let s = state();
        if s.calls == [0, 0] {
            return None;
        }
        Some(format!(
            "saved pipelines (probe): graphics {} asked, compute {} asked; {} compute calls \
             followed by a compute create on their thread ({} without a native program): \
             {} of the same code size, {} identical, {:.1}% of their dwords equal",
            s.calls[GRAPHICS],
            s.calls[COMPUTE],
            s.pairs,
            s.no_program,
            s.same_size,
            s.identical,
            100.0 * s.equal_dwords as f64 / s.dwords.max(1) as f64,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptions_have_the_console_sizes() {
        assert_eq!(size_of::<SavedStage>(), 32);
        assert_eq!(size_of::<SavedCompute>(), 40 + 32);
        assert_eq!(size_of::<SavedGraphics>(), 40 + 7 * 32);
    }

    #[test]
    fn a_call_fails_and_hands_out_nothing() {
        let mut out: This = std::ptr::dangling();
        assert_eq!(
            compute(
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                &mut out
            ),
            E_NOTIMPL
        );
        assert!(out.is_null());
        out = std::ptr::dangling();
        assert_eq!(
            graphics(
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                &mut out
            ),
            E_NOTIMPL
        );
        assert!(out.is_null());
    }
}
