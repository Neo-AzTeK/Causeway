//! `--compare --diff-targets`: what each texture and buffer the frame writes
//! holds after the unchanged run and after the run with the experiments (other
//! shaders, state, samplers), as a difference per target. The first run's
//! contents go to a folder (a frame's targets are gigabytes), the second's are
//! compared with them as they are read.

use super::look::{texel, texel_bytes};
use super::*;

/// What was saved of one target.
#[derive(Clone, Debug)]
pub(super) struct Saved {
    id: u32,
    sub: u32,
    file: PathBuf,
}

/// The largest buffer kept.
const MOST_BYTES: u64 = 256 << 20;

/// How two copies of one target differ.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Diff {
    /// Texels (bytes of a buffer) compared.
    pub of: u64,
    /// Those that differ.
    pub differing: u64,
    /// Over channels and texels (of a buffer: bytes, 0..255).
    pub mean: f64,
    pub max: f64,
    /// The mean value of the channels in each.
    pub means: (f64, f64),
}

/// Compares two texels' worth of rows of `format`; `rows` are of
/// `width * bytes` each. Channels as numbers (depth: one).
pub fn diff_rows(format: i32, bytes: usize, a: &[u8], b: &[u8]) -> Diff {
    let mut d = Diff::default();
    let (mut sum, mut channels, mut sums) = (0f64, 0u64, (0f64, 0f64));
    for (x, y) in a.chunks_exact(bytes).zip(b.chunks_exact(bytes)) {
        d.of += 1;
        if x == y {
            let v = texel(format, x);
            if v.iter().all(|c| c.is_finite()) {
                let m = v[..3].iter().map(|c| f64::from(*c)).sum::<f64>();
                sums.0 += m;
                sums.1 += m;
                channels += 3;
            }
            continue;
        }
        d.differing += 1;
        let (u, v) = (texel(format, x), texel(format, y));
        let mut worst = 0f64;
        for c in 0..3 {
            let delta = (f64::from(u[c]) - f64::from(v[c])).abs();
            if delta.is_finite() {
                sum += delta;
                worst = worst.max(delta);
                sums.0 += f64::from(u[c]);
                sums.1 += f64::from(v[c]);
            }
        }
        channels += 3;
        d.max = d.max.max(worst);
    }
    let n = channels.max(1) as f64;
    d.mean = sum / n;
    d.means = (sums.0 / n, sums.1 / n);
    d
}

/// Bytes of two buffers compared.
pub fn diff_bytes(a: &[u8], b: &[u8]) -> Diff {
    let differing = a.iter().zip(b).filter(|(x, y)| x != y).count() as u64;
    let sum: u64 = a.iter().zip(b).map(|(x, y)| u64::from(x.abs_diff(*y))).sum();
    let max = a.iter().zip(b).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0);
    let n = a.len().min(b.len()) as u64;
    Diff {
        of: n,
        differing,
        mean: sum as f64 / n.max(1) as f64,
        max: f64::from(max),
        means: (0.0, 0.0),
    }
}

impl Player {
    /// The textures (first subresource) and buffers the card writes, as
    /// `(id, sub)`.
    fn written_targets(&self) -> Vec<(u32, u32)> {
        let mut all: Vec<(u32, u32)> = self
            .frame
            .resources
            .iter()
            .filter(|r| self.card_writes.contains(&r.id) && self.objects.contains_key(&r.id))
            .filter(|r| {
                let buffer = r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0;
                if buffer { r.desc.width <= MOST_BYTES } else { r.desc.samples[0] <= 1 && !r.idle }
            })
            .map(|r| (r.id, 0))
            .collect();
        all.sort_unstable();
        all
    }

    /// Writes the targets' contents into `dir`.
    pub(super) fn save_targets(&mut self, dir: &Path) -> Result<Vec<Saved>> {
        std::fs::create_dir_all(dir)?;
        let mut saved = Vec::new();
        for (id, sub) in self.written_targets() {
            let Some(bytes) = self.contents_of(id, sub)? else {
                continue;
            };
            let file = dir.join(format!("{id}_{sub}.bin"));
            std::fs::write(&file, &bytes)?;
            saved.push(Saved { id, sub, file });
        }
        Ok(saved)
    }

    /// What differs between the saved contents and the targets now: one line
    /// each for the `top` most different, and a summary.
    pub(super) fn diff_against(&mut self, saved: &[Saved], top: usize) -> Result<Vec<String>> {
        let mut rows: Vec<(f64, String)> = Vec::new();
        let (mut same, mut differ) = (0u32, 0u32);
        for s in saved {
            let Some(now) = self.contents_of(s.id, s.sub)? else {
                continue;
            };
            let before = std::fs::read(&s.file)?;
            let Some(o) = self.objects.get(&s.id) else {
                continue;
            };
            let r = &self.frame.resources[o.index];
            let buffer = r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0;
            let name = self.called(s.id);
            let d = if buffer {
                diff_bytes(&before, &now)
            } else {
                let (f, _) = gpu::footprints(&self.device, &gpu::to_desc(&r.desc), s.sub, 1);
                let f = f[0].Footprint;
                let format = if matches!(f.Format.0, 39 | 53 | 60) { f.Format.0 } else { r.desc.format };
                match texel_bytes(format) {
                    Some(bytes) => {
                        let mut all = Diff::default();
                        let (mut sa, mut sb) = (0.0, 0.0);
                        let pitch = f.RowPitch as usize;
                        let row = f.Width as usize * bytes;
                        let (mut sum, mut channels) = (0.0, 0u64);
                        for y in 0..f.Height as usize * f.Depth as usize {
                            let (a, b) = (&before[y * pitch..][..row], &now[y * pitch..][..row]);
                            let d = diff_rows(format, bytes, a, b);
                            let n = (d.of * 3) as f64;
                            sum += d.mean * n;
                            sa += d.means.0 * n;
                            sb += d.means.1 * n;
                            channels += d.of * 3;
                            all.of += d.of;
                            all.differing += d.differing;
                            all.max = all.max.max(d.max);
                        }
                        let n = channels.max(1) as f64;
                        all.mean = sum / n;
                        all.means = (sa / n, sb / n);
                        all
                    }
                    None => diff_bytes(&before, &now),
                }
            };
            if d.differing == 0 {
                same += 1;
                continue;
            }
            differ += 1;
            let unit = if buffer { "bytes" } else { "texels" };
            rows.push((
                d.mean,
                format!(
                    "{name}{}: {:.3}% of {} {unit} differ, mean difference {:.5}, greatest {:.5}{}",
                    if buffer { String::new() } else { format!(" sub {}", s.sub) },
                    d.differing as f64 * 100.0 / d.of.max(1) as f64,
                    d.of,
                    d.mean,
                    d.max,
                    if buffer { String::new() } else { format!(" (mean value {:.5} -> {:.5})", d.means.0, d.means.1) },
                ),
            ));
        }
        rows.sort_by(|a, b| b.0.total_cmp(&a.0));
        let mut out = vec![format!(
            "targets compared after the last loop: {differ} of {} differ, {same} are the same (largest differences first)",
            differ + same
        )];
        out.extend(rows.into_iter().take(top).map(|r| format!("  {}", r.1)));
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texels_are_compared() {
        // Four R8G8B8A8_UNORM texels; the second one's red differs by 51/255.
        let a = [0u8, 0, 0, 255, 255, 0, 0, 255, 10, 10, 10, 255, 0, 0, 0, 0];
        let mut b = a;
        b[4] = 204;
        let d = diff_rows(28, 4, &a, &b);
        assert_eq!((d.of, d.differing), (4, 1));
        assert!((d.max - 0.2).abs() < 1e-6, "{}", d.max);
        assert!((d.mean - 0.2 / 12.0).abs() < 1e-6, "{}", d.mean);
        let same = diff_rows(28, 4, &a, &a);
        assert_eq!((same.differing, same.max), (0, 0.0));
    }

    #[test]
    fn bytes_are_compared() {
        let d = diff_bytes(&[1, 2, 3, 4], &[1, 2, 13, 4]);
        assert_eq!((d.of, d.differing, d.max), (4, 1, 10.0));
    }
}
