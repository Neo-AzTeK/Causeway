//! Root constants that hold the GPU address of one of our own buffers: the
//! capture keeps the address the buffer had live; the replay makes the
//! buffer again elsewhere, so each such constant is rewritten to the
//! replay's address before the list is recorded.
//!
//! Which pipelines and which constants: the table the pass that sets them
//! declares (`crate::mesh::CONVERTER_ADDRESSES` for the mesh record
//! converter). A pass that puts an address in its constants adds a row.

use std::collections::HashSet;

use super::super::wire::{self, Cmd, Frame};

/// Under one of `psos`, compute root constants (parameter 0) at word
/// `.0` and `.0 + 1` take address `.1` (low word, then high word).
#[derive(Debug, Default)]
pub(super) struct Rebase {
    pub(super) psos: HashSet<u32>,
    pub(super) words: Vec<(usize, u64)>,
}

/// Rewrites the addresses in `cmds`; how many constant commands changed.
pub(super) fn apply(cmds: &mut [Cmd], r: &Rebase) -> usize {
    if r.psos.is_empty() || r.words.is_empty() {
        return 0;
    }
    let (mut bound, mut changed) = (None, 0);
    for c in cmds {
        match c {
            Cmd::Pipeline { pso } => bound = Some(*pso),
            Cmd::Constants {
                graphics: false,
                param: 0,
                offset,
                values,
            } if bound.is_some_and(|p| r.psos.contains(&p)) => {
                let first = *offset as usize;
                let mut any = false;
                for &(word, va) in &r.words {
                    if word >= first && word + 1 < first + values.len() {
                        values[word - first] = va as u32;
                        values[word - first + 1] = (va >> 32) as u32;
                        any = true;
                    }
                }
                changed += usize::from(any);
            }
            _ => {}
        }
    }
    changed
}

/// The mesh record converter's pipelines: by name, or in a capture made
/// before it was named, by its code.
pub(super) fn converters(frame: &Frame) -> HashSet<u32> {
    static CODE: std::sync::OnceLock<Option<[u8; 32]>> = std::sync::OnceLock::new();
    let code = *CODE.get_or_init(|| crate::mesh::converter_code().map(|c| *blake3::hash(&c).as_bytes()));
    frame
        .pipelines
        .iter()
        .filter(|p| {
            p.name == crate::mesh::CONVERTER_NAME
                || p.parts.iter().any(|part| match part {
                    wire::Part::Code { blob, .. } => frame
                        .codes
                        .get(*blob as usize)
                        .is_some_and(|c| code.is_some_and(|h| h == c.hash)),
                    _ => false,
                })
        })
        .map(|p| p.id)
        .collect()
}

/// The converter's scratch and group base table, as resources of the
/// frame: by name, or for the table in a capture made before it was named,
/// the committed upload buffer of its size made next after the scratch
/// (`crate::mesh` makes the two one after the other).
pub(super) fn converter_buffers(frame: &Frame) -> Result<[u32; 2], String> {
    use windows::Win32::Graphics::Direct3D12::{D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_DIMENSION_BUFFER};
    let named = |name: &str| frame.resources.iter().find(|r| r.name == name).map(|r| r.id);
    let scratch = named(crate::mesh::SCRATCH_NAME).ok_or("no mesh scratch in the capture")?;
    if let Some(bases) = named(crate::mesh::BASES_NAME) {
        return Ok([scratch, bases]);
    }
    frame
        .resources
        .iter()
        .filter(|r| {
            r.id > scratch
                && r.name.is_empty()
                && r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0
                // Before its entries took offsets, a dword each.
                && (r.desc.width == crate::mesh::BASES_BYTES || r.desc.width == u64::from(crate::mesh::BASES) * 4)
                && matches!(&r.place, wire::Place::Committed { props, .. } if props.kind == D3D12_HEAP_TYPE_UPLOAD.0)
        })
        .map(|r| r.id)
        .min()
        .map(|bases| [scratch, bases])
        .ok_or_else(|| "no upload buffer the mesh group table's size made after the scratch".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_rewritten_only_under_the_named_pipelines() {
        let constants = |values: Vec<u32>| Cmd::Constants {
            graphics: false,
            param: 0,
            offset: 0,
            values,
        };
        let mut cmds = vec![
            constants(vec![1; 12]),
            Cmd::Pipeline { pso: 7 },
            constants(vec![1; 12]),
            Cmd::Constants {
                graphics: true,
                param: 0,
                offset: 0,
                values: vec![1; 12],
            },
            // Too short to hold the second address: the first is rewritten.
            constants(vec![1; 9]),
            Cmd::Pipeline { pso: 8 },
            constants(vec![1; 12]),
        ];
        let r = Rebase {
            psos: [7].into(),
            words: vec![(7, 0x3_1234_5678), (9, 0x4_0000_1000)],
        };
        assert_eq!(apply(&mut cmds, &r), 2);
        let values = |c: &Cmd| match c {
            Cmd::Constants { values, .. } => values.clone(),
            _ => unreachable!(),
        };
        assert_eq!(values(&cmds[0]), vec![1; 12]);
        let want = [1, 1, 1, 1, 1, 1, 1, 0x1234_5678, 3, 0x1000, 4, 1];
        assert_eq!(values(&cmds[2]), want);
        assert_eq!(values(&cmds[3]), vec![1; 12]);
        assert_eq!(values(&cmds[4]), want[..9]);
        assert_eq!(values(&cmds[6]), vec![1; 12]);
    }
}
