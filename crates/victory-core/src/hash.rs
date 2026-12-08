//! A fast hasher for small integer and pointer keys (FxHash's
//! multiply-rotate step): the standard SipHash dominated tables hashed on
//! hot paths (the shader structurizer's node sets, a submission's
//! per-copy refresh maps). Not for keys an attacker chooses.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

/// A map hashed with [`Fx`].
pub type FxMap<K, V> = HashMap<K, V, BuildHasherDefault<Fx>>;
/// A set hashed with [`Fx`].
pub type FxSet<K> = HashSet<K, BuildHasherDefault<Fx>>;

/// FxHash's multiply-rotate step.
#[derive(Default)]
pub struct Fx(u64);

impl Hasher for Fx {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(u64::from(b));
        }
    }

    fn write_u32(&mut self, n: u32) {
        self.write_u64(u64::from(n));
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Keys spread: neighbouring pointers land in distinct hashes.
    #[test]
    fn neighbouring_keys_hash_apart() {
        let hashes: FxSet<u64> = (0..1024usize)
            .map(|k| {
                let mut h = Fx::default();
                h.write_usize(0x7ff0_0000_0000 + k * 64);
                h.finish()
            })
            .collect();
        assert_eq!(hashes.len(), 1024);
    }
}
