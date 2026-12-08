//! Places in the title's code changed at load, per build (`docs/assets.md`):
//! each a site (image offset), the bytes expected there, and the bytes put
//! in their place, at most as long. The loader compares the expected bytes
//! first and leaves a site alone where they differ.
//!
//! Adapted from ReVIctory (github.com/ReTerryDavis/ReVIctory,
//! `crates/victory-loader/src/resolution.rs`, GPL-3.0-or-later), which
//! found these sites in build 1.0.2.1.
//!
//! **Render scale.** The title asks its upscaler picker which upscaler to
//! use: its own, or AMD FidelityFX (which the picker returns on Series S
//! with a flag set). Its own upscaler renders at a scale of the output size
//! that one instruction stores, 2/3 (1280x720 for a 1920x1080 output). A
//! scale asked for ([`render_scale`]) makes the picker return the title's
//! own upscaler and that instruction store the scale. The largest size the
//! title allocates for rendering stays at 2/3, so a smaller scale renders
//! into part of those targets.

use crate::KnownBuild;

/// A place in the image to change: its offset, what it is, and the bytes
/// expected there.
#[derive(Debug)]
pub struct Site {
    pub at: usize,
    pub what: &'static str,
    pub bytes: &'static [u8],
}

/// One change to make: the site and the bytes for it (at most as long as
/// the site's expected bytes), and the value asked for, to log.
#[derive(Debug)]
pub struct Patch {
    pub site: &'static Site,
    pub code: Vec<u8>,
    pub value: String,
}

/// The upscaler picker, to its first `ret`: the title's own upscaler, or
/// FidelityFX where a flag is set.
const PICKER: Site = Site {
    at: 0x7e93f0,
    what: "upscaler picker",
    bytes: &[
        0x48, 0x83, 0xec, 0x28, 0x80, 0x3d, 0x6d, 0xf0, 0x3a, 0x07, 0x00, 0x75, 0x09, 0x83, 0x3d, 0x68, 0xf0, 0x3a, 0x07, 0x00,
        0x74, 0x28, 0xe8, 0x35, 0xbd, 0x88, 0xff, 0x8a, 0x0d, 0x5b, 0xf0, 0x3a, 0x07, 0x80, 0xe1, 0x40, 0x80, 0xf9, 0x01, 0xb9,
        0x07, 0x00, 0x00, 0x00, 0x83, 0xd9, 0x00, 0x84, 0xc0, 0xb8, 0x06, 0x00, 0x00, 0x00, 0x0f, 0x45, 0xc1, 0x48, 0x83, 0xc4,
        0x28, 0xc3,
    ],
};

/// The picker's answer for the title's own upscaler.
const OWN_UPSCALER: u32 = 6;

/// The title's own upscaler storing its render scale: `mov dword
/// [rcx+90h], 2/3`.
const OWN_SCALE: Site = Site {
    at: 0x28f1e78,
    what: "the title's own upscaler's render scale",
    bytes: &[0xc7, 0x81, 0x90, 0x00, 0x00, 0x00, 0xab, 0xaa, 0x2a, 0x3f],
};

/// The builds these sites were found in.
const SITES_FOUND_IN: &[&str] = &["b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93"];

/// The lowest and highest render scale asked for.
pub const RENDER_SCALES: std::ops::RangeInclusive<f32> = 0.5..=1.0;

/// The changes that make `build` render at `scale` of its output size with
/// its own upscaler; `None` for a build without these sites or a scale
/// outside [`RENDER_SCALES`].
pub fn render_scale(build: &KnownBuild, scale: f32) -> Option<Vec<Patch>> {
    if !SITES_FOUND_IN.iter().any(|b| b.eq_ignore_ascii_case(build.blake3)) || !RENDER_SCALES.contains(&scale) {
        return None;
    }
    // mov eax, kind ; ret
    let mut picker = vec![0xb8];
    picker.extend(OWN_UPSCALER.to_le_bytes());
    picker.push(0xc3);
    // The same store, of `scale`.
    let mut store = OWN_SCALE.bytes[..6].to_vec();
    store.extend(scale.to_le_bytes());
    Some(vec![
        Patch { site: &PICKER, code: picker, value: format!("returns {OWN_UPSCALER}") },
        Patch { site: &OWN_SCALE, code: store, value: format!("{scale}") },
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build() -> &'static KnownBuild {
        crate::identify(SITES_FOUND_IN[0]).expect("a known build")
    }

    #[test]
    fn each_change_fits_its_site_and_keeps_the_instruction() {
        let patches = render_scale(build(), 0.5).expect("sites for this build");
        for p in &patches {
            assert!(p.code.len() <= p.site.bytes.len(), "{}", p.site.what);
        }
        let store = &patches[1].code;
        assert_eq!(store[..6], OWN_SCALE.bytes[..6], "the same store");
        assert_eq!(f32::from_le_bytes(store[6..10].try_into().unwrap()), 0.5);
        assert_eq!(patches[0].code, [0xb8, 6, 0, 0, 0, 0xc3]);
    }

    #[test]
    fn the_title_stores_two_thirds() {
        assert_eq!(f32::from_le_bytes(OWN_SCALE.bytes[6..10].try_into().unwrap()), 2.0 / 3.0);
    }

    #[test]
    fn other_builds_and_scales_get_nothing() {
        let other = KnownBuild { label: "another", blake3: "00", startup_archive: "" };
        assert!(render_scale(&other, 0.5).is_none());
        assert!(render_scale(build(), 0.4).is_none());
        assert!(render_scale(build(), 1.5).is_none());
    }
}
