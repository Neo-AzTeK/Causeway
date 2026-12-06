//! The only place that names addresses in the title's code (docs/assets.md
//! allows per-build offsets under our own names, and short byte signatures).
//! One file per hooked area; each lists its [`Site`]s for a build, and the
//! code that installs them (`apps/victory`) reads each site's first bytes
//! from the loaded image, asks [`verify`], and writes only on a match: a
//! hook that does not match is skipped (and said so once, by its name) and
//! detection does its work. Nothing is ever patched on a mismatch.

pub mod heap;
pub mod heap_events;

/// One function to hook, in one exact executable.
#[derive(Debug, Clone, Copy)]
pub struct Site {
    /// Our name for it, for the log.
    pub name: &'static str,
    /// Its offset in the image.
    pub rva: usize,
    /// Its first whole instructions, five bytes or more, position
    /// independent: what the jump displaces, compared before any write.
    pub prologue: &'static [u8],
    /// Offsets in the prologue of the 32-bit displacements of its
    /// RIP-relative operands.
    pub rip_relative: &'static [usize],
}

/// Why a site is not hooked.
#[derive(Debug, PartialEq, Eq)]
pub enum Skip {
    /// The image's bytes at the site could not be read.
    Unreadable,
    /// They differ from the expected prologue.
    Differs,
}

/// Checks `site` against the image: `read(rva, len)` gives the bytes the
/// loaded image holds there, if it can.
pub fn verify(site: &Site, read: impl Fn(usize, usize) -> Option<Vec<u8>>) -> Result<(), Skip> {
    match read(site.rva, site.prologue.len()) {
        None => Err(Skip::Unreadable),
        Some(found) if found == site.prologue => Ok(()),
        Some(_) => Err(Skip::Differs),
    }
}

/// The sites of every area for `build`, if the build is one we have them for.
pub fn sites(build: &crate::KnownBuild) -> Vec<Site> {
    if build.label == crate::KNOWN_BUILDS[0].label {
        heap::SERIES_1_0_2_1.to_vec()
    } else {
        Vec::new()
    }
}

/// The graphics heap's structure layouts for `build`, if we have them.
pub fn heap_layout(build: &crate::KnownBuild) -> Option<&'static heap::Layout> {
    (build.label == crate::KNOWN_BUILDS[0].label).then_some(&heap::LAYOUT_SERIES_1_0_2_1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODE: [u8; 8] = [0x90, 0x48, 0x8D, 0x44, 0x0A, 0xFF, 0xC3, 0xCC];

    fn site(rva: usize, prologue: &'static [u8]) -> Site {
        Site { name: "t", rva, prologue, rip_relative: &[] }
    }

    fn image(rva: usize, len: usize) -> Option<Vec<u8>> {
        CODE.get(rva..rva + len).map(<[u8]>::to_vec)
    }

    #[test]
    fn a_matching_prologue_installs() {
        assert_eq!(verify(&site(1, &CODE[1..6]), image), Ok(()));
    }

    #[test]
    fn a_different_prologue_is_skipped() {
        assert_eq!(verify(&site(2, &CODE[1..6]), image), Err(Skip::Differs));
    }

    #[test]
    fn an_unreadable_site_is_skipped() {
        assert_eq!(verify(&site(6, &CODE[1..6]), image), Err(Skip::Unreadable));
    }

    #[test]
    fn unknown_builds_have_no_sites() {
        let other = crate::KnownBuild {
            label: "other",
            blake3: "",
            startup_archive: "",
        };
        assert!(sites(&other).is_empty());
        assert!(!sites(&crate::KNOWN_BUILDS[0]).is_empty());
    }
}
