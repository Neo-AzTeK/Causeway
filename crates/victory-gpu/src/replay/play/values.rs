//! One lane's register values at one draw or dispatch: `--values`.
//! The command's shaders are translated once more to trace one pixel's (or
//! compute thread's) lane ([`victory_shader::emit::Options::value_probe`]):
//! each register value an instruction writes goes, in order, to the views'
//! written-pages bitmap's root view past its two bit ranges. The frame is
//! run with a buffer of ours bound there for that command alone, and one
//! that takes the marks of every other command (and theirs, past the
//! bitmap's end) instead of the title's bitmap.

use super::edit::PROBE;
use super::*;
use anyhow::ensure;
use victory_shader::emit::{VALUE_PROBE_AT, VALUE_PROBE_BYTES, VALUE_PROBE_RECORD, VALUE_PROBE_RECORDS};

/// The buffer the command's trace goes to.
const TRACE: u32 = u32::MAX - 6;
/// The buffer every other command's marks go to.
const SINK: u32 = u32::MAX - 7;

const UNORDERED_ACCESS: i32 = 0x8;
const COPY_SOURCE: i32 = 0x800;

/// One register value an instruction wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Value {
    /// The instruction's place (bytes into the program).
    pub place: u32,
    /// `v<n>`, or `s<n>` with [`victory_shader::emit::VALUE_PROBE_SCALAR`].
    pub reg: u32,
    pub value: u32,
    /// The write's number in the instruction.
    pub k: u32,
}

/// The title shaders of the pipeline bound at command `at` (list, place in
/// the frame; command), as `(stage, hash)`.
pub fn shaders_at(folder: &Path, at: (u32, usize)) -> Result<std::collections::BTreeSet<(String, String)>> {
    let frame = Frame::read(&find(folder)?.join("frame.bin"))?;
    let list = frame
        .submits
        .iter()
        .flat_map(|s| s.lists.iter().copied().filter(|&l| l != MISSING))
        .nth(at.0 as usize)
        .with_context(|| format!("no list {} in the frame", at.0))?;
    let cmds = Cmd::all(&frame.lists[list as usize].commands.0)?;
    ensure!(at.1 < cmds.len(), "list {} has {} commands", at.0, cmds.len());
    let pso = cmds[..at.1]
        .iter()
        .rev()
        .find_map(|c| match c {
            Cmd::Pipeline { pso } => Some(*pso),
            _ => None,
        })
        .with_context(|| format!("no pipeline bound before {}:{}", at.0, at.1))?;
    let p = frame
        .pipelines
        .iter()
        .find(|p| p.id == pso)
        .with_context(|| format!("pipeline {pso} not in the capture"))?;
    let mut all = std::collections::BTreeSet::new();
    for part in &p.parts {
        if let wire::Part::Code { blob, .. } = part
            && let Some(hash) = title_hash(p, *blob)
        {
            let start = p.name.find(hash).unwrap_or(0);
            let stage = p.name[..start].trim_end().rsplit(['[', ' ']).next().unwrap_or("");
            all.insert((stage.to_owned(), hash.to_owned()));
        }
    }
    Ok(all)
}

/// Whether a command draws (`Some(true)`), dispatches (`Some(false)`), or
/// may do either (an indirect call: `None`).
fn graphics(c: &Cmd) -> Option<bool> {
    match c {
        Cmd::Draw { .. } | Cmd::DrawIndexed { .. } | Cmd::DispatchMesh { .. } => Some(true),
        Cmd::Dispatch { .. } => Some(false),
        _ => None,
    }
}

/// The lists of `submits` with every root view of `bitmap` moved to
/// [`SINK`], the marks' view bound to it after each root signature given
/// one (`marks`: root signature, parameter), and the command `at` bound to
/// [`TRACE`] instead, its records copied into [`PROBE`] after it.
pub(super) fn instrument(
    submits: &[Vec<Vec<Cmd>>],
    bitmap: u32,
    marks: &HashMap<u32, u32>,
    at: (u32, usize),
) -> Result<Vec<Vec<Vec<Cmd>>>> {
    let mut made = submits.to_vec();
    let target = std::mem::take(
        made.iter_mut()
            .flatten()
            .nth(at.0 as usize)
            .with_context(|| format!("no list {} in the frame", at.0))?,
    );
    // Every other list's marks go to the sink too.
    for list in made.iter_mut().flatten() {
        let mut out = Vec::with_capacity(list.len());
        for mut c in std::mem::take(list) {
            sink(&mut c, bitmap);
            let after = match &c {
                Cmd::RootSignature { graphics, root } => marks.get(root).map(|&p| bind(*graphics, p, SINK)),
                _ => None,
            };
            out.push(c);
            out.extend(after);
        }
        *list = out;
    }
    let cmds = made.iter_mut().flatten().nth(at.0 as usize).expect("the list");
    // The marks' parameter, by (graphics).
    let mut param: [Option<u32>; 2] = [None; 2];
    let mut out = Vec::new();
    let mut found = false;
    for (n, mut c) in target.into_iter().enumerate() {
        match &c {
            Cmd::RootSignature { graphics, root } => {
                param[usize::from(*graphics)] = marks.get(root).copied();
            }
            Cmd::RootView { graphics, param: p, va, .. } if va.res() == Some(bitmap) => {
                param[usize::from(*graphics)] = Some(*p);
            }
            _ => {}
        }
        sink(&mut c, bitmap);
        if n != at.1 {
            let after = match &c {
                Cmd::RootSignature { graphics, root } => marks.get(root).map(|&p| bind(*graphics, p, SINK)),
                _ => None,
            };
            out.push(c);
            out.extend(after);
            continue;
        }
        let sides: Vec<(bool, u32)> = match graphics(&c) {
            Some(g) => param[usize::from(g)].map(|p| (g, p)).into_iter().collect(),
            None => [false, true].into_iter().filter_map(|g| param[usize::from(g)].map(|p| (g, p))).collect(),
        };
        ensure!(
            !sides.is_empty(),
            "{}:{}: its root signature has no marks' view (a capture without read marks?)",
            at.0,
            at.1
        );
        out.extend(sides.iter().map(|&(g, p)| bind(g, p, TRACE)));
        out.push(c);
        out.push(Cmd::Barriers {
            all: vec![Barrier::Transition { flags: 0, res: TRACE, sub: ALL, before: UNORDERED_ACCESS, after: COPY_SOURCE }],
        });
        out.push(Cmd::CopyBuffer {
            dst: PROBE,
            dst_at: 0,
            src: TRACE,
            src_at: u64::from(VALUE_PROBE_AT),
            len: u64::from(VALUE_PROBE_BYTES),
        });
        out.extend(sides.iter().map(|&(g, p)| bind(g, p, SINK)));
        found = true;
    }
    ensure!(found, "list {} has no command {}", at.0, at.1);
    *cmds = out;
    Ok(made)
}

/// `res` bound as the root view `param`.
fn bind(graphics: bool, param: u32, res: u32) -> Cmd {
    Cmd::RootView { graphics, kind: 3, param, va: Va::At { res, offset: 0 } }
}

/// A root view of `bitmap` moved to [`SINK`].
fn sink(c: &mut Cmd, bitmap: u32) {
    if let Cmd::RootView { va, .. } = c
        && va.res() == Some(bitmap)
    {
        *va = Va::At { res: SINK, offset: 0 };
    }
}

/// The records of a trace area.
pub fn records(bytes: &[u8]) -> (u32, Vec<Value>) {
    let words: Vec<u32> = bytes.as_chunks::<4>().0.iter().map(|w| u32::from_le_bytes(*w)).collect();
    let asked = words.first().copied().unwrap_or(0);
    let kept = (asked.min(VALUE_PROBE_RECORDS) as usize).min(words.len().saturating_sub(4) / 4);
    let per = (VALUE_PROBE_RECORD / 4) as usize;
    let all = words[per..]
        .chunks(per)
        .take(kept)
        .map(|r| Value { place: r[0], reg: r[1], value: r[2], k: r[3] })
        .collect();
    (asked, all)
}

impl Player {
    /// Runs the frame once with the command `at`'s lane traced (module
    /// notes): its shaders must be the traced ones (`Options::shaders`) and
    /// `Options::marks` set. The number of records asked for and those kept.
    pub fn values(&mut self, o: &Options, at: (u32, usize)) -> Result<(u32, Vec<Value>)> {
        ensure!(o.marks, "--values: the root signatures need the marks' view (Options::marks)");
        let bitmap = self
            .frame
            .resources
            .iter()
            .find(|r| r.name == crate::shadow::VIEW_MARKS_NAME)
            .map_or(u32::MAX, |r| r.id);
        let mut report = Report::default();
        let submits = self.edited(o, &mut report, &[])?;
        let made = instrument(&submits, bitmap, &self.mark_params, at)?;
        let len = u64::from(VALUE_PROBE_AT + VALUE_PROBE_BYTES);
        for id in [TRACE, SINK] {
            let (b, _) = gpu::buffer(&self.device, D3D12_HEAP_TYPE_DEFAULT, len, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS)?;
            self.extra.insert(id, b);
        }
        let bytes = self.probed(o, &made, u64::from(VALUE_PROBE_BYTES));
        self.extra.remove(&TRACE);
        self.extra.remove(&SINK);
        Ok(records(&bytes?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_alone_is_traced_and_the_bitmap_goes_to_the_sink() {
        let view = |res| Cmd::RootView { graphics: false, kind: 3, param: 5, va: Va::At { res, offset: 0 } };
        let dispatch = Cmd::Dispatch { groups: [1, 1, 1] };
        let root = Cmd::RootSignature { graphics: false, root: 4 };
        let list = vec![root.clone(), dispatch.clone(), view(9), dispatch.clone(), dispatch.clone()];
        let marks: HashMap<u32, u32> = [(4, 6)].into();
        let made = instrument(&[vec![list.clone(), list]], 9, &marks, (1, 3)).unwrap();
        let first = &made[0][0];
        assert_eq!(first[1], Cmd::RootView { graphics: false, kind: 3, param: 6, va: Va::At { res: SINK, offset: 0 } });
        assert_eq!(first[3], view(SINK), "the title's bitmap: the sink");
        assert!(!first.iter().any(|c| matches!(c, Cmd::CopyBuffer { .. })), "another list");
        let second = &made[0][1];
        let traced = second.iter().position(|c| *c == Cmd::RootView { graphics: false, kind: 3, param: 5, va: Va::At { res: TRACE, offset: 0 } });
        let traced = traced.expect("bound to the trace, at the bitmap's parameter");
        assert_eq!(second[traced + 1], dispatch, "command 3");
        assert!(matches!(second[traced + 3], Cmd::CopyBuffer { dst: PROBE, src: TRACE, .. }));
        assert_eq!(second[traced + 4], view(SINK), "back to the sink");
        assert_eq!(second.last(), Some(&dispatch), "command 4 as it was, the sink bound");
    }

    #[test]
    fn records_are_read_up_to_the_count() {
        let mut words = vec![2u32, 0, 0, 0, 0x34, 1, 9, 0, 0x38, 0x104, 28, 1, 7, 7, 7, 7];
        words.resize(4 * 8, 0);
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let (asked, all) = records(&bytes);
        assert_eq!(asked, 2);
        assert_eq!(all, vec![Value { place: 0x34, reg: 1, value: 9, k: 0 }, Value { place: 0x38, reg: 0x104, value: 28, k: 1 }]);
    }
}
