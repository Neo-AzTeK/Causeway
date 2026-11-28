//! Lossy host textures, opt-in (`VICTORY_LOSSY=1`; `docs/memory-design.md`,
//! "Lossy, optional"): title textures of 8-bit RGBA that are only sampled
//! are made in BC7 on the host, a quarter of the video memory, and their
//! contents encoded on upload (`victory_formats::bc7`, mode 6). It changes
//! the picture, so it is off by default.
//!
//! Which textures: 2D, one sample, R8G8B8A8 UNORM or sRGB, no render
//! target, depth or unordered use, mip 0 a whole number of 4x4 blocks (the
//! host's rule for block formats). Their views are made in the matching
//! BC7 format; copies into or out of them are dropped (BC7 and RGBA do not
//! copy into each other), counted and warned once. Their contents take the
//! CPU way of `crate::texture` (detiled, then encoded), never the GPU
//! conversion or the store.

/// `DXGI_FORMAT_R8G8B8A8_UNORM`, `_UNORM_SRGB`, `DXGI_FORMAT_BC7_UNORM`,
/// `_UNORM_SRGB`.
const RGBA: u32 = 28;
const RGBA_SRGB: u32 = 29;
const BC7: u32 = 98;
const BC7_SRGB: u32 = 99;

/// Whether lossy textures are on (`VICTORY_LOSSY=1`).
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_LOSSY").is_some_and(|v| v == "1");
        if on {
            tracing::warn!("VICTORY_LOSSY: sampled RGBA textures are made in BC7 (lossy)");
        }
        on
    })
}

/// The BC7 format a texture of host format `format` is made in, if one
/// with these traits is taken (`dimension` 3 is 2D; `flags` the host's
/// render target, depth, unordered and no-shader-access bits), else `None`.
pub(crate) fn host_format(dimension: u32, format: u32, width: u64, height: u32, samples: u32, flags: u32) -> Option<u32> {
    const TEXTURE_2D: u32 = 3;
    const USES: u32 = 1 | 2 | 4 | 8;
    let bc7 = view_format(format)?;
    (dimension == TEXTURE_2D && samples == 1 && flags & USES == 0 && width.is_multiple_of(4) && height.is_multiple_of(4)).then_some(bc7)
}

/// The BC7 format a view of RGBA `format` reads a lossy texture in.
pub(crate) fn view_format(format: u32) -> Option<u32> {
    match format {
        RGBA => Some(BC7),
        RGBA_SRGB => Some(BC7_SRGB),
        _ => None,
    }
}

/// The RGBA format a BC7 format stands for (what its texels are detiled to).
pub(crate) fn texel_format(bc7: u32) -> u32 {
    if bc7 == BC7_SRGB { RGBA_SRGB } else { RGBA }
}

/// Lossy textures made, their bytes, and the bytes they would have taken
/// in RGBA; copies dropped for touching one.
static MADE: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// A lossy texture of `bytes` was made, in place of `rgba` bytes.
pub(crate) fn made(bytes: u64, rgba: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    MADE[0].fetch_add(1, Relaxed);
    MADE[1].fetch_add(bytes, Relaxed);
    MADE[2].fetch_add(rgba, Relaxed);
}

/// A copy touching a lossy texture was dropped (`what` names it, warned
/// once).
pub(crate) fn dropped(what: &str) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| tracing::warn!(what, "a copy into or out of a lossy (BC7) texture is dropped"));
    MADE[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Whether title resource `resource`'s host texture is lossy.
#[cfg(windows)]
pub(crate) fn is(resource: crate::object::This) -> bool {
    crate::resource::host_copy(resource).is_some_and(|c| c.lossy)
}

/// The log line's part, empty when off.
pub(crate) fn line() -> Option<String> {
    use std::sync::atomic::Ordering::Relaxed;
    on().then(|| {
        format!(
            "lossy textures made since the start: {} ({:.0} MB, {:.0} MB in RGBA), copies dropped {}",
            MADE[0].load(Relaxed),
            MADE[1].load(Relaxed) as f64 / 1e6,
            MADE[2].load(Relaxed) as f64 / 1e6,
            MADE[3].load(Relaxed)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_sampled_rgba_2d_textures_of_whole_blocks_are_taken() {
        assert_eq!(host_format(3, RGBA, 256, 128, 1, 0), Some(BC7));
        assert_eq!(host_format(3, RGBA_SRGB, 4, 4, 1, 0), Some(BC7_SRGB));
        // A render target, depth or unordered use (the GPU writes it), or
        // none by shaders.
        for flags in [1, 2, 4, 8] {
            assert_eq!(host_format(3, RGBA, 256, 128, 1, flags), None);
        }
        // Not whole blocks, multisampled, 3D, another format.
        assert_eq!(host_format(3, RGBA, 250, 128, 1, 0), None);
        assert_eq!(host_format(3, RGBA, 256, 130, 1, 0), None);
        assert_eq!(host_format(3, RGBA, 256, 128, 4, 0), None);
        assert_eq!(host_format(4, RGBA, 256, 128, 1, 0), None);
        assert_eq!(host_format(3, 87, 256, 128, 1, 0), None);
        assert_eq!(texel_format(BC7_SRGB), RGBA_SRGB);
        assert_eq!(texel_format(BC7), RGBA);
    }
}
