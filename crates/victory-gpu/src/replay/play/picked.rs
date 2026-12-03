//! Which heap slots each draw and dispatch took, measured: `--picked`.
//! Translated shaders mark every view they take from the heap at a computed
//! index (`victory_shader::emit`, "Read marks") in the host's bitmap
//! ([`crate::shadow::VIEW_MARKS_NAME`]). The frame is run with that bitmap's
//! read bits cleared before each command that binds it and copied out after:
//! what the command picked, not what a root constant may lead to.

use super::edit::PROBE;
use super::*;

/// The upload buffer of zeros the read bits are cleared from.
const ZEROS: u32 = u32::MAX - 4;

/// Of the bitmap: where its read bits start, in bytes.
const READS_AT: u64 = (victory_shader::emit::VIEW_WRITE_BITS / 8) as u64;

/// The most bytes the copies may take in all.
const MOST: u64 = 2 << 30;

/// Heap slots each command took: by list (place in the frame) and command.
pub type Picked = HashMap<(u32, usize), Vec<u32>>;

const COMMON: u32 = 0;
const UNORDERED_ACCESS: u32 = 0x8;
const COPY_DEST: u32 = 0x400;
const COPY_SOURCE: u32 = 0x800;

fn transition(res: u32, before: u32, after: u32) -> Barrier {
    Barrier::Transition {
        flags: 0,
        res,
        sub: ALL,
        before: before as i32,
        after: after as i32,
    }
}

/// Whether a command runs shaders.
fn work(c: &Cmd) -> bool {
    matches!(
        c,
        Cmd::Draw { .. } | Cmd::DrawIndexed { .. } | Cmd::Dispatch { .. } | Cmd::DispatchMesh { .. } | Cmd::Indirect { .. }
    )
}

/// The lists of `submits` with each command in `lists` that binds `bitmap`
/// as a root view cleared before (the read bits) and copied out after, into
/// [`PROBE`] at `len` bytes a command; the commands so looked at, in order.
/// A root signature in `marks` (root signature, its parameter of the
/// bitmap's view; [`Options::marks`]) binds the bitmap as it is set.
/// The bitmap starts each list in the common state (decayed, as the host
/// keeps it) and is promoted where the list's own work binds it: it goes
/// back to unordered access after each copy.
pub(super) fn instrument(
    submits: &[Vec<Vec<Cmd>>],
    bitmap: u32,
    marks: &HashMap<u32, u32>,
    lists: (u32, u32),
    len: u64,
) -> (Vec<Vec<Vec<Cmd>>>, Vec<(u32, usize)>) {
    let mut made = submits.to_vec();
    let mut asked = Vec::new();
    for (here, cmds) in made.iter_mut().flatten().enumerate() {
        let here = here as u32;
        // (Every list binds the bitmap where `marks` says: its shaders mark.)
        let looked = here >= lists.0 && here <= lists.1;
        // Root views by (graphics, parameter); the bitmap's state.
        let mut views: HashMap<(bool, u32), u32> = HashMap::new();
        let mut state = COMMON;
        let mut out = Vec::new();
        for (n, c) in std::mem::take(cmds).into_iter().enumerate() {
            match &c {
                Cmd::RootSignature { graphics, root } => {
                    views.retain(|k, _| k.0 != *graphics);
                    if let Some(&param) = marks.get(root) {
                        views.insert((*graphics, param), bitmap);
                    }
                }
                Cmd::RootView { graphics, param, va, .. } => {
                    match va.res() {
                        Some(res) => views.insert((*graphics, *param), res),
                        None => views.remove(&(*graphics, *param)),
                    };
                }
                _ => {}
            }
            if !(looked && work(&c) && views.values().any(|&r| r == bitmap)) {
                out.push(c);
                continue;
            }
            out.push(Cmd::Barriers { all: vec![transition(bitmap, state, COPY_DEST)] });
            out.push(Cmd::CopyBuffer { dst: bitmap, dst_at: READS_AT, src: ZEROS, src_at: 0, len });
            out.push(Cmd::Barriers { all: vec![transition(bitmap, COPY_DEST, UNORDERED_ACCESS)] });
            out.push(c);
            out.push(Cmd::Barriers { all: vec![transition(bitmap, UNORDERED_ACCESS, COPY_SOURCE)] });
            out.push(Cmd::CopyBuffer {
                dst: PROBE,
                dst_at: asked.len() as u64 * len,
                src: bitmap,
                src_at: READS_AT,
                len,
            });
            out.push(Cmd::Barriers { all: vec![transition(bitmap, COPY_SOURCE, UNORDERED_ACCESS)] });
            state = UNORDERED_ACCESS;
            asked.push((here, n));
        }
        *cmds = out;
    }
    (made, asked)
}

/// The set bits of `bytes`, as slots.
fn slots(bytes: &[u8]) -> Vec<u32> {
    let mut out = Vec::new();
    for (w, word) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let mut x = u32::from_le_bytes(*word);
        while x != 0 {
            out.push(w as u32 * 32 + x.trailing_zeros());
            x &= x - 1;
        }
    }
    out
}

impl Player {
    /// Runs the frame once and says which heap slots each draw and dispatch
    /// of `lists` took (module notes).
    pub fn picked(&mut self, o: &Options, lists: (u32, u32)) -> Result<Picked> {
        let bitmap = self
            .frame
            .resources
            .iter()
            .find(|r| r.name == crate::shadow::VIEW_MARKS_NAME)
            .map(|r| r.id)
            .context("no read-marks bitmap in this capture: its shaders mark no heap reads (VICTORY_READ_MARKS=0?)")?;
        // The bits of the largest view heap, whole words.
        let most_slots = self
            .frame
            .descriptor_heaps
            .iter()
            .filter(|h| h.kind != D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER.0)
            .map(|h| h.count)
            .max()
            .unwrap_or(0)
            .min(victory_shader::emit::VIEW_READ_BITS);
        let len = u64::from(most_slots.div_ceil(32).max(1)) * 4;
        let mut report = Report::default();
        let submits = self.edited(o, &mut report, &[])?;
        let (made, asked) = instrument(&submits, bitmap, &self.mark_params, lists, len);
        let total = asked.len() as u64 * len;
        if total > MOST {
            bail!(
                "--picked: {} commands bind the bitmap in lists {}..{}: {} MB of copies, over {} MB; give fewer lists",
                asked.len(),
                lists.0,
                lists.1,
                total >> 20,
                MOST >> 20
            );
        }
        let (zeros, _) = gpu::buffer(&self.device, D3D12_HEAP_TYPE_UPLOAD, len, D3D12_RESOURCE_FLAG_NONE)?;
        self.extra.insert(ZEROS, zeros);
        let bytes = self.probed(o, &made, total);
        self.extra.remove(&ZEROS);
        let bytes = bytes?;
        Ok(asked
            .iter()
            .enumerate()
            .map(|(i, at)| (*at, slots(&bytes[i * len as usize..][..len as usize])))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_that_binds_the_bitmap_is_cleared_before_and_copied_after() {
        let view = |res| Cmd::RootView { graphics: false, kind: 3, param: 5, va: Va::At { res, offset: 0 } };
        let dispatch = Cmd::Dispatch { groups: [1, 1, 1] };
        let list = vec![view(9), dispatch.clone(), view(7), dispatch.clone(), view(9), dispatch.clone()];
        let (made, asked) = instrument(&[vec![list]], 9, &HashMap::new(), (0, 0), 64);
        assert_eq!(asked, vec![(0, 1), (0, 5)], "the second dispatch binds another buffer");
        let cmds = &made[0][0];
        let barrier = |i: usize| match &cmds[i] {
            Cmd::Barriers { all } => match all[..] {
                [Barrier::Transition { before, after, .. }] => (before as u32, after as u32),
                _ => panic!(),
            },
            _ => panic!("{i}"),
        };
        assert_eq!(barrier(1), (COMMON, COPY_DEST), "decayed at the list's start");
        assert_eq!(cmds[4], dispatch);
        assert!(matches!(cmds[6], Cmd::CopyBuffer { dst: PROBE, dst_at: 0, src: 9, src_at: READS_AT, len: 64 }));
        let second = cmds.iter().rposition(|c| *c == dispatch).unwrap();
        assert_eq!(barrier(second - 3), (UNORDERED_ACCESS, COPY_DEST), "promoted by the first");
        assert!(matches!(cmds[second + 2], Cmd::CopyBuffer { dst_at: 64, .. }));
    }

    #[test]
    fn a_root_signature_given_the_view_binds_the_bitmap() {
        let root = Cmd::RootSignature { graphics: false, root: 4 };
        let dispatch = Cmd::Dispatch { groups: [1, 1, 1] };
        let marks: HashMap<u32, u32> = [(4, 6)].into();
        let (made, asked) = instrument(&[vec![vec![root.clone(), dispatch.clone()]]], 9, &marks, (0, 0), 64);
        assert_eq!(asked, vec![(0, 1)], "the dispatch keeps its number");
        assert_eq!(made[0][0][0], root, "no command added");
        assert!(matches!(made[0][0][4], Cmd::Dispatch { .. }), "cleared before");
    }

    #[test]
    fn set_bits_are_slots() {
        assert_eq!(slots(&[0b101, 0, 0, 0, 0, 0, 0, 0x80]), vec![0, 2, 63]);
    }
}
