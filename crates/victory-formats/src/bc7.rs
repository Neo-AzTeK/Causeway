//! BC7 encoding, lossy (`docs/memory-design.md`, "Lossy, optional"): 8-bit
//! RGBA texels to 16-byte blocks of 4x4, a quarter of the bytes. Only mode 6
//! is written (one subset, 7-bit endpoints with a shared low bit each, 4-bit
//! indices, alpha with colour): simple and fast, and close to the best mode
//! on smooth or photographic texels; sharp two-colour edges lose most. The
//! picture changes, so callers make it opt-in.

/// Bytes of one encoded block.
pub const BLOCK: usize = 16;

/// Mode 6's interpolation weights (of 64), per 4-bit index.
const WEIGHTS: [u32; 16] = [0, 4, 9, 13, 17, 21, 26, 30, 34, 38, 43, 47, 51, 55, 60, 64];

/// Least-squares refits of the endpoints after the first fit.
const REFITS: usize = 2;

/// A texel's value between endpoints `a` and `b` at `index`, per channel.
fn mix(a: [u8; 4], b: [u8; 4], index: usize) -> [u8; 4] {
    let w = WEIGHTS[index];
    std::array::from_fn(|c| (((64 - w) * u32::from(a[c]) + w * u32::from(b[c]) + 32) >> 6) as u8)
}

fn distance(a: [u8; 4], b: [u8; 4]) -> u32 {
    (0..4).map(|c| (i32::from(a[c]) - i32::from(b[c])).pow(2) as u32).sum()
}

/// Endpoints as mode 6 stores them: 7 bits per channel and one low bit each.
#[derive(Clone, Copy)]
struct Ends {
    high: [[u8; 4]; 2],
    low: [u8; 2],
}

impl Ends {
    /// The 8-bit endpoints these decode to.
    fn colours(self) -> [[u8; 4]; 2] {
        std::array::from_fn(|e| std::array::from_fn(|c| self.high[e][c] << 1 | self.low[e]))
    }

    /// The closest stored endpoints to `ends` (8-bit, per channel), of the
    /// four choices of low bits.
    fn nearest(ends: [[f32; 4]; 2]) -> [Ends; 4] {
        std::array::from_fn(|choice| {
            let low = [(choice & 1) as u8, (choice >> 1) as u8];
            let high = std::array::from_fn(|e| {
                std::array::from_fn(|c| ((ends[e][c] - f32::from(low[e])) / 2.0).round().clamp(0.0, 127.0) as u8)
            });
            Ends { high, low }
        })
    }
}

/// The best index for each texel between `colours`, and the block's error.
fn indices(texels: &[[u8; 4]; 16], colours: [[u8; 4]; 2]) -> ([u8; 16], u32) {
    let palette: [[u8; 4]; 16] = std::array::from_fn(|i| mix(colours[0], colours[1], i));
    let mut out = [0u8; 16];
    let mut error = 0;
    for (t, texel) in texels.iter().enumerate() {
        let (best, e) = (0..16).map(|i| (i, distance(palette[i], *texel))).min_by_key(|&(_, e)| e).unwrap_or((0, 0));
        out[t] = best as u8;
        error += e;
    }
    (out, error)
}

/// Endpoints that fit `texels` best for these `indices` (least squares on
/// each channel), 8-bit, unrounded; `None` if every texel has one weight.
fn refit(texels: &[[u8; 4]; 16], indices: &[u8; 16]) -> Option<[[f32; 4]; 2]> {
    // Each texel is (1-t) a + t b: solve the 2x2 normal equations.
    let (mut aa, mut ab, mut bb) = (0f32, 0f32, 0f32);
    let mut ax = [0f32; 4];
    let mut bx = [0f32; 4];
    for (texel, &i) in texels.iter().zip(indices) {
        let t = WEIGHTS[i as usize] as f32 / 64.0;
        let s = 1.0 - t;
        aa += s * s;
        ab += s * t;
        bb += t * t;
        for c in 0..4 {
            ax[c] += s * f32::from(texel[c]);
            bx[c] += t * f32::from(texel[c]);
        }
    }
    let det = aa * bb - ab * ab;
    if det.abs() < 1e-6 {
        return None;
    }
    let a = std::array::from_fn(|c| ((bb * ax[c] - ab * bx[c]) / det).clamp(0.0, 255.0));
    let b = std::array::from_fn(|c| ((aa * bx[c] - ab * ax[c]) / det).clamp(0.0, 255.0));
    Some([a, b])
}

/// The first endpoints: the texels' extremes along their main axis (the
/// one of largest spread, by a few power steps on the covariance).
fn extremes(texels: &[[u8; 4]; 16]) -> [[f32; 4]; 2] {
    let mean: [f32; 4] = std::array::from_fn(|c| texels.iter().map(|t| f32::from(t[c])).sum::<f32>() / 16.0);
    let mut cov = [[0f32; 4]; 4];
    for t in texels {
        let d: [f32; 4] = std::array::from_fn(|c| f32::from(t[c]) - mean[c]);
        for i in 0..4 {
            for j in 0..4 {
                cov[i][j] += d[i] * d[j];
            }
        }
    }
    let mut axis = [1f32, 1.0, 1.0, 1.0];
    for _ in 0..8 {
        let next: [f32; 4] = std::array::from_fn(|i| (0..4).map(|j| cov[i][j] * axis[j]).sum());
        let len = next.iter().map(|v| v * v).sum::<f32>().sqrt();
        if len < 1e-6 {
            break;
        }
        axis = next.map(|v| v / len);
    }
    let along = |t: &[u8; 4]| (0..4).map(|c| (f32::from(t[c]) - mean[c]) * axis[c]).sum::<f32>();
    let (lo, hi) = texels.iter().map(along).fold((f32::MAX, f32::MIN), |(lo, hi), v| (lo.min(v), hi.max(v)));
    let at = |v: f32| std::array::from_fn(|c| (mean[c] + v * axis[c]).clamp(0.0, 255.0));
    [at(lo), at(hi)]
}

/// The best stored endpoints near `ends` for `texels`, with their indices
/// and error.
fn best(texels: &[[u8; 4]; 16], ends: [[f32; 4]; 2]) -> (Ends, [u8; 16], u32) {
    Ends::nearest(ends)
        .into_iter()
        .map(|e| {
            let (i, err) = indices(texels, e.colours());
            (e, i, err)
        })
        .min_by_key(|r| r.2)
        .expect("four choices")
}

/// One 4x4 block of texels (rows top to bottom, RGBA) as mode 6.
pub fn encode_block(texels: &[[u8; 4]; 16]) -> [u8; BLOCK] {
    let (mut ends, mut idx, mut err) = best(texels, extremes(texels));
    for _ in 0..REFITS {
        if err == 0 {
            break;
        }
        let Some(fit) = refit(texels, &idx) else { break };
        let (e, i, r) = best(texels, fit);
        if r >= err {
            break;
        }
        (ends, idx, err) = (e, i, r);
    }
    // The first texel's index has an implied top bit of 0: swap the
    // endpoints (and mirror the indices) if it is 8 or more.
    if idx[0] >= 8 {
        ends = Ends { high: [ends.high[1], ends.high[0]], low: [ends.low[1], ends.low[0]] };
        idx = idx.map(|i| 15 - i);
    }
    pack(ends, &idx)
}

/// Mode 6's bit layout, from bit 0: the mode (bit 6 set), R0 R1 G0 G1 B0 B1
/// A0 A1 (7 bits each), the two low bits, then the indices (the first in 3
/// bits, the others in 4).
fn pack(ends: Ends, idx: &[u8; 16]) -> [u8; BLOCK] {
    let mut bits = 1u128 << 6;
    let mut at = 7;
    let mut put = |value: u128, n: u32| {
        bits |= value << at;
        at += n;
    };
    for c in 0..4 {
        put(u128::from(ends.high[0][c]), 7);
        put(u128::from(ends.high[1][c]), 7);
    }
    put(u128::from(ends.low[0]), 1);
    put(u128::from(ends.low[1]), 1);
    for (i, &v) in idx.iter().enumerate() {
        put(u128::from(v), if i == 0 { 3 } else { 4 });
    }
    bits.to_le_bytes()
}

/// A mode 6 block's texels (for tests and checks; other modes are not read).
pub fn decode_block(block: &[u8; BLOCK]) -> Option<[[u8; 4]; 16]> {
    let bits = u128::from_le_bytes(*block);
    if bits & 0x7f != 1 << 6 {
        return None;
    }
    let mut at = 7;
    let mut take = |n: u32| {
        let v = (bits >> at) & ((1 << n) - 1);
        at += n;
        v as u8
    };
    let mut high = [[0u8; 4]; 2];
    let [first, second] = &mut high;
    for (a, b) in first.iter_mut().zip(second.iter_mut()) {
        *a = take(7);
        *b = take(7);
    }
    let low = [take(1), take(1)];
    let colours = Ends { high, low }.colours();
    Some(std::array::from_fn(|i| mix(colours[0], colours[1], usize::from(take(if i == 0 { 3 } else { 4 })))))
}

/// Encodes a `width` x `height` image of RGBA rows `pitch` bytes apart into
/// blocks, rows of blocks `out_pitch` bytes apart (`out` holds every row of
/// blocks). Edge blocks repeat the last texel row and column.
pub fn encode(rgba: &[u8], width: usize, height: usize, pitch: usize, out: &mut [u8], out_pitch: usize) {
    for by in 0..height.div_ceil(4) {
        for bx in 0..width.div_ceil(4) {
            let texels: [[u8; 4]; 16] = std::array::from_fn(|i| {
                let x = (bx * 4 + i % 4).min(width - 1);
                let y = (by * 4 + i / 4).min(height - 1);
                let at = y * pitch + x * 4;
                [rgba[at], rgba[at + 1], rgba[at + 2], rgba[at + 3]]
            });
            let at = by * out_pitch + bx * BLOCK;
            out[at..at + BLOCK].copy_from_slice(&encode_block(&texels));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Peak signal-to-noise ratio, dB, of `got` against `want` (all channels).
    fn psnr(want: &[[u8; 4]; 16], got: &[[u8; 4]; 16]) -> f64 {
        let mse = want.iter().zip(got).map(|(a, b)| f64::from(distance(*a, *b))).sum::<f64>() / 64.0;
        if mse == 0.0 { f64::INFINITY } else { 10.0 * (255.0f64 * 255.0 / mse).log10() }
    }

    #[test]
    fn a_flat_block_comes_back_within_a_step_of_the_stored_precision() {
        for colour in [[0, 0, 0, 0], [255, 255, 255, 255], [12, 200, 77, 128], [1, 2, 3, 4]] {
            let texels = [colour; 16];
            let got = decode_block(&encode_block(&texels)).expect("mode 6");
            for t in got {
                assert!((0..4).all(|c| (i32::from(t[c]) - i32::from(colour[c])).abs() <= 1), "{colour:?} -> {t:?}");
            }
        }
    }

    #[test]
    fn a_gradient_keeps_its_detail() {
        // A ramp in colour and alpha: mode 6's home ground.
        let texels: [[u8; 4]; 16] = std::array::from_fn(|i| {
            let v = (i * 16) as u8;
            [v, 255 - v, v / 2, 200 - v / 4]
        });
        let got = decode_block(&encode_block(&texels)).expect("mode 6");
        assert!(psnr(&texels, &got) > 40.0, "{} dB", psnr(&texels, &got));
    }

    #[test]
    fn noise_stays_close_and_the_first_index_fits_three_bits() {
        // A fixed pseudo-random block (xorshift).
        let mut s = 0x9e37_79b9u32;
        for _ in 0..200 {
            let texels: [[u8; 4]; 16] = std::array::from_fn(|_| {
                std::array::from_fn(|_| {
                    s ^= s << 13;
                    s ^= s >> 17;
                    s ^= s << 5;
                    (s >> 24) as u8
                })
            });
            // A first index of 8 or more not swapped away would shift every
            // later index by a bit, and the decoded block would be garbage.
            let got = decode_block(&encode_block(&texels)).expect("mode 6");
            // Noise in all channels: one line through RGBA space loses much,
            // but it stays near the block's spread.
            assert!(psnr(&texels, &got) > 10.0, "{} dB", psnr(&texels, &got));
        }
    }

    #[test]
    fn an_image_not_a_multiple_of_four_fills_its_edge_blocks() {
        let (w, h) = (6, 5);
        let rgba: Vec<u8> = (0..w * h).flat_map(|i| [i as u8 * 8, 100, 50, 255]).collect();
        let (bw, bh) = (2, 2);
        let mut out = vec![0u8; bw * bh * BLOCK];
        encode(&rgba, w, h, w * 4, &mut out, bw * BLOCK);
        for b in out.chunks(BLOCK) {
            let block: &[u8; BLOCK] = b.try_into().unwrap();
            let got = decode_block(block).expect("mode 6");
            assert!(got.iter().all(|t| t[3] >= 254 && (i32::from(t[1]) - 100).abs() <= 2));
        }
    }
}
