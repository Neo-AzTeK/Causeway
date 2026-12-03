//! Experiments with pipeline state, root signatures and sampler descriptors
//! (`--pso`, `--root`, `--sampler`): a recorded frame run again with a depth
//! test, a blend, a sampler filter or a root signature flag changed where the
//! replay makes the objects. Parsing and the byte edits here are plain (no
//! device); `play` applies them where pipelines, root signatures and
//! descriptor heaps are made.
//!
//! The spec is `<selector>:<field>=<value>[,<field>=<value>...]`; the selector
//! is the last `:` before the first `=`, so names may hold colons.
//!
//! | switch | selector | fields |
//! |---|---|---|
//! | `--pso` | `*`, a pipeline's number, or text in its name or DXIL hash; `@<list>:<from>[..<to>]` after it: those draws alone | `depth.enable`, `depth.write`, `depth.func`, `stencil.enable`, `stencil.read_mask`, `stencil.write_mask`, `stencil.{front.,back.}{fail,depth_fail,pass,func}`, `blend[N].{enable,src,dst,op,src_alpha,dst_alpha,op_alpha,logic,logic_op,write_mask}` (without `[N]`: all targets), `blend.independent`, `blend.alpha_to_coverage`, `raster.{fill,cull,front_ccw,depth_bias,depth_bias_clamp,slope_bias,depth_clip,multisample,line_aa,forced_samples,conservative}`, `sample_mask`, `dsv_format` |
//! | `--root` | `*`, a root signature's number, or text as for `--pso` (its pipelines' root signatures) | `flags` (`flags+`, `flags-`: names joined by `\|`, or a number), `sampler[N].<sampler field>` (without `[N]`: all static samplers) |
//! | `--sampler` | `*`, a slot of the sampler heap, or `a..b` | `filter`, `address`, `address_u/v/w`, `bias`, `aniso`, `compare`, `border`, `min_lod`, `max_lod` |

use super::wire::Part;

/// Which of the pipelines (or the root signatures of those) an edit is of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Select {
    All,
    Id(u32),
    /// In the name or a DXIL hash.
    Text(String),
}

impl Select {
    fn parse(text: &str) -> Select {
        match text.trim() {
            "*" => Select::All,
            t => match t.parse::<u32>() {
                Ok(id) if t.len() < 8 => Select::Id(id),
                _ => Select::Text(t.strip_prefix("name=").or(t.strip_prefix("hash=")).unwrap_or(t).to_owned()),
            },
        }
    }

    /// Whether it names a pipeline.
    pub fn matches_pipeline(&self, id: u32, name: &str, hashes: &[String]) -> bool {
        match self {
            Select::All => true,
            Select::Id(i) => *i == id,
            Select::Text(t) => name.contains(t.as_str()) || hashes.iter().any(|h| h.contains(t.as_str())),
        }
    }
}

/// `<selector>:<field>=<value>,...`, as the selector and the pairs.
fn split(text: &str) -> Result<(&str, Vec<(String, String)>), String> {
    let eq = text.find('=').ok_or_else(|| format!("{text}: no `=`; expected <selector>:<field>=<value>"))?;
    let colon = text[..eq]
        .rfind(':')
        .ok_or_else(|| format!("{text}: no selector; expected <selector>:<field>=<value>"))?;
    let mut pairs = Vec::new();
    for part in text[colon + 1..].split(',') {
        let (f, v) = part
            .split_once('=')
            .ok_or_else(|| format!("{part}: not <field>=<value>"))?;
        pairs.push((f.trim().to_owned(), v.trim().to_owned()));
    }
    Ok((&text[..colon], pairs))
}

/// How a field's value is written.
#[derive(Clone, Copy, Debug)]
enum Vals {
    Bool,
    Num,
    Float,
    Names(&'static [(&'static str, u32)]),
}

const COMPARE: &[(&str, u32)] = &[
    ("never", 1),
    ("less", 2),
    ("equal", 3),
    ("less_equal", 4),
    ("greater", 5),
    ("not_equal", 6),
    ("greater_equal", 7),
    ("always", 8),
];
const STENCIL_OP: &[(&str, u32)] = &[
    ("keep", 1),
    ("zero", 2),
    ("replace", 3),
    ("incr_sat", 4),
    ("decr_sat", 5),
    ("invert", 6),
    ("incr", 7),
    ("decr", 8),
];
const BLEND: &[(&str, u32)] = &[
    ("zero", 1),
    ("one", 2),
    ("src_color", 3),
    ("inv_src_color", 4),
    ("src_alpha", 5),
    ("inv_src_alpha", 6),
    ("dest_alpha", 7),
    ("inv_dest_alpha", 8),
    ("dest_color", 9),
    ("inv_dest_color", 10),
    ("src_alpha_sat", 11),
    ("blend_factor", 14),
    ("inv_blend_factor", 15),
    ("src1_color", 16),
    ("inv_src1_color", 17),
    ("src1_alpha", 18),
    ("inv_src1_alpha", 19),
];
const BLEND_OP: &[(&str, u32)] = &[("add", 1), ("subtract", 2), ("rev_subtract", 3), ("min", 4), ("max", 5)];
const LOGIC_OP: &[(&str, u32)] = &[
    ("clear", 0),
    ("set", 1),
    ("copy", 2),
    ("copy_inverted", 3),
    ("noop", 4),
    ("invert", 5),
    ("and", 6),
    ("nand", 7),
    ("or", 8),
    ("nor", 9),
    ("xor", 10),
    ("equiv", 11),
];
const DEPTH_WRITE: &[(&str, u32)] = &[("zero", 0), ("none", 0), ("all", 1)];
const FILL: &[(&str, u32)] = &[("wireframe", 2), ("solid", 3)];
const CULL: &[(&str, u32)] = &[("none", 1), ("front", 2), ("back", 3)];
const ADDRESS: &[(&str, u32)] = &[("wrap", 1), ("mirror", 2), ("clamp", 3), ("border", 4), ("mirror_once", 5)];
const FILTER: &[(&str, u32)] = &[
    ("point", 0x00),
    ("point_mip_linear", 0x01),
    ("linear", 0x15),
    ("linear_mip_point", 0x14),
    ("anisotropic", 0x55),
    ("comparison_point", 0x80),
    ("comparison_linear", 0x95),
    ("comparison_anisotropic", 0xd5),
    ("minimum_point", 0x100),
    ("minimum_linear", 0x115),
    ("maximum_point", 0x180),
    ("maximum_linear", 0x195),
];
/// Root signature flags.
const ROOT_FLAGS: &[(&str, u32)] = &[
    ("none", 0),
    ("allow_input_assembler_input_layout", 1),
    ("deny_vertex_shader_root_access", 2),
    ("deny_hull_shader_root_access", 4),
    ("deny_domain_shader_root_access", 8),
    ("deny_geometry_shader_root_access", 0x10),
    ("deny_pixel_shader_root_access", 0x20),
    ("allow_stream_output", 0x40),
    ("local_root_signature", 0x80),
    ("deny_amplification_shader_root_access", 0x100),
    ("deny_mesh_shader_root_access", 0x200),
    ("cbv_srv_uav_heap_directly_indexed", 0x400),
    ("sampler_heap_directly_indexed", 0x800),
];

impl Vals {
    fn parse(self, text: &str) -> Result<u32, String> {
        let number = |t: &str| -> Option<u32> {
            match t.strip_prefix("0x") {
                Some(h) => u32::from_str_radix(h, 16).ok(),
                None => t.parse::<i64>().ok().map(|v| v as u32),
            }
        };
        let lower = text.to_ascii_lowercase();
        match self {
            Vals::Bool => match lower.as_str() {
                "1" | "true" | "on" | "yes" => Ok(1),
                "0" | "false" | "off" | "no" => Ok(0),
                _ => Err(format!("{text}: not a boolean (0, 1, true, false)")),
            },
            Vals::Num => number(&lower).ok_or_else(|| format!("{text}: not a number")),
            Vals::Float => lower
                .parse::<f32>()
                .map(f32::to_bits)
                .map_err(|_| format!("{text}: not a number")),
            Vals::Names(names) => {
                // Names joined by `|` (flags), or a number.
                let mut all = 0;
                for piece in lower.split('|') {
                    let piece = piece.trim();
                    all |= match names.iter().find(|(n, _)| *n == piece) {
                        Some((_, v)) => *v,
                        None => number(piece).ok_or_else(|| {
                            let known: Vec<&str> = names.iter().map(|n| n.0).collect();
                            format!("{text}: not one of {} or a number", known.join(", "))
                        })?,
                    };
                }
                Ok(all)
            }
        }
    }
}

/// One field of a state structure: where it lies in each form of the
/// structure (by the subobject's type), its size, how it reads.
#[derive(Clone, Debug)]
struct Def {
    /// The groups of subobject types (a form of the structure each).
    at: Vec<(i32, usize)>,
    width: usize,
    vals: Vals,
    /// For blend: the distance between targets, and which one.
    each: Option<(usize, Option<u32>)>,
    /// What a missing structure is made as: its first type.
    group: Group,
    /// Blend fields of a target other than the first need independent blend.
    independent: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Group {
    Blend,
    Raster,
    Depth,
    Other(i32),
}

impl Group {
    /// The subobject types that hold the structure.
    fn kinds(self) -> Vec<i32> {
        match self {
            Group::Blend => vec![BLEND_PART],
            Group::Raster => vec![10, 27, 28],
            Group::Depth => vec![11, 21, 26],
            Group::Other(k) => vec![k],
        }
    }
}

const BLEND_PART: i32 = 8;
const RASTER: [i32; 2] = [10, 27];
const DEPTH: [i32; 2] = [11, 21];
/// The bytes of one target in a blend description.
const TARGET: usize = 40;

fn resolve(field: &str) -> Result<Def, String> {
    let plain = |group, at: Vec<(i32, usize)>, width, vals| Def {
        at,
        width,
        vals,
        each: None,
        group,
        independent: false,
    };
    let depth = |at: usize, width, vals| plain(Group::Depth, DEPTH.iter().map(|k| (*k, at)).collect(), width, vals);
    let raster = |at: usize, vals| plain(Group::Raster, RASTER.iter().map(|k| (*k, at)).collect(), 4, vals);
    // The two sides of the stencil: the first form's offsets (12 + 8 + 16 * side)
    // and the third's (stencil operations are 20 bytes there).
    let stencil = |side: usize, op: usize, vals| {
        let mut d = depth(20 + 16 * side + 4 * op, 4, vals);
        d.at.push((26, 16 + 20 * side + 4 * op));
        d
    };
    let masks = |side: Option<usize>, write: bool| {
        let mut d = depth(16 + usize::from(write), 1, Vals::Num);
        if let Some(s) = side {
            d.at = vec![(26, 32 + 20 * s + usize::from(write))];
        } else {
            d.at.extend([(26, 32 + usize::from(write)), (26, 52 + usize::from(write))]);
        }
        d
    };
    // `blend[N].x`.
    let (name, rt) = match field.split_once('[') {
        Some((n, rest)) => {
            let (i, tail) = rest.split_once(']').ok_or_else(|| format!("{field}: no `]`"))?;
            let i: u32 = i.parse().map_err(|_| format!("{field}: not a target number"))?;
            if i > 7 {
                return Err(format!("{field}: targets are 0..7"));
            }
            (format!("{n}{tail}"), Some(i))
        }
        None => (field.to_owned(), None),
    };
    if rt.is_some() && !name.starts_with("blend.") {
        return Err(format!("{field}: only blend fields have a target"));
    }
    let target = |at: usize, vals| {
        let mut d = plain(Group::Blend, vec![(BLEND_PART, 8 + at)], 4, vals);
        d.each = Some((TARGET, rt));
        d.independent = rt.is_some_and(|n| n > 0);
        d
    };
    Ok(match name.as_str() {
        "depth.enable" => depth(0, 4, Vals::Bool),
        "depth.write" => depth(4, 4, Vals::Names(DEPTH_WRITE)),
        "depth.func" => depth(8, 4, Vals::Names(COMPARE)),
        "stencil.enable" => depth(12, 4, Vals::Bool),
        "stencil.read_mask" => masks(None, false),
        "stencil.write_mask" => masks(None, true),
        "stencil.front.read_mask" => masks(Some(0), false),
        "stencil.front.write_mask" => masks(Some(0), true),
        "stencil.back.read_mask" => masks(Some(1), false),
        "stencil.back.write_mask" => masks(Some(1), true),
        n if n.starts_with("stencil.") => {
            // `stencil.[front.|back.]<op>`: both sides without a side.
            let rest = &n["stencil.".len()..];
            let (sides, op) = match rest.split_once('.') {
                Some(("front", op)) => (vec![0], op),
                Some(("back", op)) => (vec![1], op),
                _ => (vec![0, 1], rest),
            };
            let (index, vals) = match op {
                "fail" => (0, STENCIL_OP),
                "depth_fail" => (1, STENCIL_OP),
                "pass" => (2, STENCIL_OP),
                "func" => (3, COMPARE),
                _ => return Err(format!("{field}: not a stencil field")),
            };
            let mut d = stencil(sides[0], index, Vals::Names(vals));
            for s in &sides[1..] {
                d.at.extend(stencil(*s, index, Vals::Names(vals)).at);
            }
            d
        }
        "blend.alpha_to_coverage" => plain(Group::Blend, vec![(BLEND_PART, 0)], 4, Vals::Bool),
        "blend.independent" => plain(Group::Blend, vec![(BLEND_PART, 4)], 4, Vals::Bool),
        "blend.enable" => target(0, Vals::Bool),
        "blend.logic" => target(4, Vals::Bool),
        "blend.src" => target(8, Vals::Names(BLEND)),
        "blend.dst" => target(12, Vals::Names(BLEND)),
        "blend.op" => target(16, Vals::Names(BLEND_OP)),
        "blend.src_alpha" => target(20, Vals::Names(BLEND)),
        "blend.dst_alpha" => target(24, Vals::Names(BLEND)),
        "blend.op_alpha" => target(28, Vals::Names(BLEND_OP)),
        "blend.logic_op" => target(32, Vals::Names(LOGIC_OP)),
        "blend.write_mask" => {
            let mut d = target(36, Vals::Num);
            d.width = 1;
            d
        }
        "raster.fill" => raster(0, Vals::Names(FILL)),
        "raster.cull" => raster(4, Vals::Names(CULL)),
        "raster.front_ccw" => raster(8, Vals::Bool),
        // (The second form's bias is a float.)
        "raster.depth_bias" => Def {
            at: vec![(10, 12)],
            ..raster(12, Vals::Num)
        },
        "raster.depth_bias_f" => Def {
            at: vec![(27, 12)],
            ..raster(12, Vals::Float)
        },
        "raster.depth_bias_clamp" => raster(16, Vals::Float),
        "raster.slope_bias" => raster(20, Vals::Float),
        "raster.depth_clip" => raster(24, Vals::Bool),
        "raster.multisample" => raster(28, Vals::Bool),
        "raster.line_aa" => raster(32, Vals::Bool),
        "raster.forced_samples" => raster(36, Vals::Num),
        "raster.conservative" => raster(40, Vals::Num),
        "sample_mask" => plain(Group::Other(9), vec![(9, 0)], 4, Vals::Num),
        "dsv_format" => plain(Group::Other(16), vec![(16, 0)], 4, Vals::Num),
        _ => return Err(format!("{field}: not a state field this tool edits")),
    })
}

/// `<list>:<from>[..<to>]`.
fn scope(text: &str) -> Result<(u32, usize, usize), String> {
    let bad = || format!("@{text}: expected @<list>:<from>[..<to>]");
    let (list, range) = text.split_once(':').ok_or_else(bad)?;
    let n = |t: &str| t.trim().parse::<usize>().map_err(|_| bad());
    let (from, to) = match range.split_once("..") {
        Some((a, b)) => (n(a)?, n(b)?),
        None => (n(range)?, n(range)?),
    };
    if to < from {
        return Err(bad());
    }
    Ok((n(list)? as u32, from, to))
}

/// A field to set and its value.
#[derive(Clone, Debug)]
struct Set {
    name: String,
    def: Def,
    value: u32,
}

/// An edit of the pipelines a selector names.
#[derive(Clone, Debug)]
pub struct PsoEdit {
    pub select: Select,
    sets: Vec<Set>,
    pub text: String,
    /// With `<selector>@<list>:<from>[..<to>]`: only for the draws and
    /// dispatches of that list in that range (their recorded numbers), which
    /// bind an edited copy of the pipeline; every other draw keeps it.
    pub at: Option<(u32, usize, usize)>,
}

impl PsoEdit {
    pub fn parse(text: &str) -> Result<PsoEdit, String> {
        let (select, pairs) = split(text)?;
        let (select, at) = match select.rsplit_once('@') {
            Some((select, at)) => (select, Some(scope(at)?)),
            None => (select, None),
        };
        let mut sets = Vec::new();
        for (name, value) in pairs {
            let def = resolve(&name)?;
            let value = def.vals.parse(&value).map_err(|e| format!("{name}: {e}"))?;
            sets.push(Set { name, def, value });
        }
        Ok(PsoEdit {
            select: Select::parse(select),
            sets,
            text: text.to_owned(),
            at,
        })
    }

    /// The parts of a pipeline with the fields set, and what changed (`Err`:
    /// not an edit of this pipeline, why).
    pub fn apply(&self, parts: &[Part]) -> Result<(Vec<Part>, Vec<String>), String> {
        if parts
            .iter()
            .any(|p| matches!(p, Part::Code { kind, .. } if *kind == 6))
        {
            return Err("a compute pipeline has no state of this kind".into());
        }
        let mut parts = parts.to_vec();
        let mut changes = Vec::new();
        for set in &self.sets {
            let d = &set.def;
            // The structure this field lies in, made when it was not kept.
            let index = parts
                .iter()
                .position(|p| matches!(p, Part::Plain { kind, .. } if d.at.iter().any(|(k, _)| k == kind)));
            let index = match index {
                Some(i) => i,
                None => {
                    if let Some(Part::Plain { kind, .. }) = parts
                        .iter()
                        .find(|p| matches!(p, Part::Plain { kind, .. } if d.group.kinds().contains(kind)))
                    {
                        return Err(format!("{}: this pipeline keeps its state in a form (type {kind}) this field is not in", set.name));
                    }
                    let kind = d.at[0].0;
                    parts.push(Part::Plain {
                        kind,
                        data: super::wire::Blob(default_of(kind)),
                    });
                    parts.len() - 1
                }
            };
            let Part::Plain { kind, data } = &mut parts[index] else {
                continue;
            };
            let writes: Vec<usize> = d.at.iter().filter(|(k, _)| k == kind).map(|(_, at)| *at).collect();
            if writes.is_empty() {
                return Err(format!("{}: this pipeline keeps its state in a form (type {kind}) this does not edit", set.name));
            }
            let targets: Vec<u32> = match d.each {
                Some((_, Some(n))) => vec![n],
                Some((_, None)) => (0..8).collect(),
                None => vec![0],
            };
            for at in writes {
                for t in &targets {
                    let at = at + d.each.map_or(0, |(stride, _)| stride * *t as usize);
                    let Some(bytes) = data.0.get_mut(at..at + d.width) else {
                        return Err(format!("{}: the state kept is too short", set.name));
                    };
                    let old = bytes
                        .iter()
                        .enumerate()
                        .fold(0u32, |a, (i, b)| a | u32::from(*b) << (8 * i));
                    bytes.copy_from_slice(&set.value.to_le_bytes()[..d.width]);
                    if old != set.value {
                        changes.push(format!("{} {old:#x} -> {:#x}", set.name, set.value));
                    }
                }
            }
            if d.independent
                && let Some(Part::Plain { data, .. }) = parts.iter_mut().find(|p| matches!(p, Part::Plain { kind: BLEND_PART, .. }))
                && data.0.len() >= 8
                && data.0[4] == 0
            {
                // Targets after the first are only read with independent blend.
                data.0[4] = 1;
                changes.push("blend.independent 0 -> 1 (a target other than the first was set)".into());
            }
        }
        changes.dedup();
        Ok((parts, changes))
    }
}

/// D3D12's defaults for a state structure that a pipeline did not set.
fn default_of(kind: i32) -> Vec<u8> {
    let mut b = Vec::new();
    let mut int = |v: u32| b.extend(v.to_le_bytes());
    match kind {
        BLEND_PART => {
            int(0);
            int(0);
            for _ in 0..8 {
                // Blend off, logic off, one * source + zero * destination.
                for v in [0, 0, 2, 1, 1, 2, 1, 1, 4] {
                    int(v);
                }
                int(0xf);
            }
        }
        10 | 27 => {
            for v in [3, 3, 0, 0, 0, 0, 1, 0, 0, 0, 0] {
                int(v);
            }
        }
        11 | 21 => {
            for v in [1, 1, 2, 0, 0x0000_ffff] {
                int(v);
            }
            // Keep, keep, keep, always on both sides.
            for _ in 0..2 {
                for v in [1, 1, 1, 8] {
                    int(v);
                }
            }
        }
        _ => int(0),
    }
    b
}

/// A change to sampler fields, the same for the descriptors of a heap and the
/// static samplers of a root signature.
#[derive(Clone, Debug, PartialEq)]
pub enum SamplerSet {
    Filter(u32),
    Address([Option<u32>; 3]),
    Bias(f32),
    Aniso(u32),
    Compare(u32),
    /// 0 transparent black, 1 opaque black, 2 opaque white.
    Border(u32),
    MinLod(f32),
    MaxLod(f32),
}

fn sampler_field(name: &str, value: &str) -> Result<SamplerSet, String> {
    let float = |v: &str| v.parse::<f32>().map_err(|_| format!("{v}: not a number"));
    let names = |names| Vals::Names(names).parse(value).map_err(|e| format!("{name}: {e}"));
    Ok(match name {
        "filter" => SamplerSet::Filter(names(FILTER)?),
        "address" => {
            let a = names(ADDRESS)?;
            SamplerSet::Address([Some(a); 3])
        }
        "address_u" => SamplerSet::Address([Some(names(ADDRESS)?), None, None]),
        "address_v" => SamplerSet::Address([None, Some(names(ADDRESS)?), None]),
        "address_w" => SamplerSet::Address([None, None, Some(names(ADDRESS)?)]),
        "bias" => SamplerSet::Bias(float(value)?),
        "aniso" => SamplerSet::Aniso(Vals::Num.parse(value)?),
        "compare" => SamplerSet::Compare(names(COMPARE)?),
        "border" => SamplerSet::Border(names(&[("transparent", 0), ("black", 1), ("white", 2)])?),
        "min_lod" => SamplerSet::MinLod(float(value)?),
        "max_lod" => SamplerSet::MaxLod(float(value)?),
        _ => return Err(format!("{name}: not a sampler field (filter, address, address_u/v/w, bias, aniso, compare, border, min_lod, max_lod)")),
    })
}

impl SamplerSet {
    /// Into a `D3D12_SAMPLER_DESC` as bytes (52).
    pub fn put(&self, d: &mut [u8]) {
        let int = |d: &mut [u8], at: usize, v: u32| d[at..at + 4].copy_from_slice(&v.to_le_bytes());
        match self {
            SamplerSet::Filter(v) => int(d, 0, *v),
            SamplerSet::Address(a) => {
                for (i, v) in a.iter().enumerate() {
                    if let Some(v) = v {
                        int(d, 4 + 4 * i, *v);
                    }
                }
            }
            SamplerSet::Bias(v) => int(d, 16, v.to_bits()),
            SamplerSet::Aniso(v) => int(d, 20, *v),
            SamplerSet::Compare(v) => int(d, 24, *v),
            SamplerSet::Border(c) => {
                let (rgb, a) = match c {
                    0 => (0.0f32, 0.0f32),
                    1 => (0.0, 1.0),
                    _ => (1.0, 1.0),
                };
                for i in 0..4 {
                    int(d, 28 + 4 * i, if i == 3 { a } else { rgb }.to_bits());
                }
            }
            SamplerSet::MinLod(v) => int(d, 44, v.to_bits()),
            SamplerSet::MaxLod(v) => int(d, 48, v.to_bits()),
        }
    }
}

/// Which slots of the sampler heap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slots {
    All,
    Range(u32, u32),
}

/// An edit of sampler descriptors.
#[derive(Clone, Debug)]
pub struct SamplerEdit {
    pub slots: Slots,
    pub sets: Vec<SamplerSet>,
    pub text: String,
}

impl SamplerEdit {
    pub fn parse(text: &str) -> Result<SamplerEdit, String> {
        let (select, pairs) = split(text)?;
        let slots = match select.trim() {
            "*" => Slots::All,
            s => match s.split_once("..") {
                Some((a, b)) => Slots::Range(
                    a.trim().parse().map_err(|_| format!("{s}: not a slot range"))?,
                    b.trim().parse().map_err(|_| format!("{s}: not a slot range"))?,
                ),
                None => {
                    let n = s.parse().map_err(|_| format!("{s}: not `*`, a slot or a range"))?;
                    Slots::Range(n, n)
                }
            },
        };
        let sets = pairs
            .iter()
            .map(|(n, v)| sampler_field(n, v))
            .collect::<Result<_, _>>()?;
        Ok(SamplerEdit {
            slots,
            sets,
            text: text.to_owned(),
        })
    }

    pub fn holds(&self, slot: u32) -> bool {
        match self.slots {
            Slots::All => true,
            Slots::Range(a, b) => (a..=b).contains(&slot),
        }
    }
}

/// How an edit of a root signature's flags changes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlagOp {
    Set,
    Add,
    Remove,
}

/// An edit of root signatures.
#[derive(Clone, Debug)]
pub struct RootEdit {
    pub select: Select,
    pub flags: Vec<(FlagOp, u32)>,
    /// Static samplers: which (none: all), and the changes.
    pub samplers: Vec<(Option<u32>, SamplerSet)>,
    pub text: String,
}

impl RootEdit {
    pub fn parse(text: &str) -> Result<RootEdit, String> {
        let (select, pairs) = split(text)?;
        let (mut flags, mut samplers) = (Vec::new(), Vec::new());
        for (name, value) in pairs {
            let (base, op) = match name.strip_suffix('+') {
                Some(b) => (b, FlagOp::Add),
                None => match name.strip_suffix('-') {
                    Some(b) => (b, FlagOp::Remove),
                    None => (name.as_str(), FlagOp::Set),
                },
            };
            if base == "flags" {
                flags.push((op, Vals::Names(ROOT_FLAGS).parse(&value).map_err(|e| format!("flags: {e}"))?));
                continue;
            }
            let rest = base
                .strip_prefix("sampler")
                .ok_or_else(|| format!("{name}: not `flags` or `sampler[N].<field>`"))?;
            let (index, field) = match rest.strip_prefix('[') {
                Some(r) => {
                    let (i, f) = r.split_once("].").ok_or_else(|| format!("{name}: not sampler[N].<field>"))?;
                    (Some(i.parse().map_err(|_| format!("{name}: not a sampler number"))?), f)
                }
                None => (None, rest.strip_prefix('.').ok_or_else(|| format!("{name}: not sampler.<field>"))?),
            };
            samplers.push((index, sampler_field(field, &value)?));
        }
        Ok(RootEdit {
            select: Select::parse(select),
            flags,
            samplers,
            text: text.to_owned(),
        })
    }

    /// The flags a root signature of `old` has after it.
    pub fn new_flags(&self, old: u32) -> u32 {
        self.flags.iter().fold(old, |f, (op, v)| match op {
            FlagOp::Set => *v,
            FlagOp::Add => f | v,
            FlagOp::Remove => f & !v,
        })
    }
}

/// The host's deserializer of a serialized root signature (any version).
fn deserializer(
    blob: &[u8],
) -> windows::core::Result<windows::Win32::Graphics::Direct3D12::ID3D12VersionedRootSignatureDeserializer> {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::core::Interface;
    let mut out: *mut std::ffi::c_void = std::ptr::null_mut();
    // SAFETY: the bytes live through the call; the object it makes is ours.
    unsafe {
        D3D12CreateVersionedRootSignatureDeserializer(
            blob.as_ptr().cast(),
            blob.len(),
            &ID3D12VersionedRootSignatureDeserializer::IID,
            &mut out,
        )?;
        Ok(ID3D12VersionedRootSignatureDeserializer::from_raw(out))
    }
}

/// A root signature's blob with the edit's flags and static samplers
/// changed (the host's own deserializer and serializer, no device).
pub fn edit_root_blob(blob: &[u8], e: &RootEdit) -> Result<Vec<u8>, String> {
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    use windows::Win32::Graphics::Direct3D12::*;
    // SAFETY: the deserializer owns the description it hands out; the
    // serializer copies what it is given before this returns.
    unsafe {
        let de = deserializer(blob).map_err(|x| format!("the root signature is not read: {x}"))?;
        let desc = de
            .GetRootSignatureDescAtVersion(D3D_ROOT_SIGNATURE_VERSION_1_1)
            .map_err(|x| format!("not as version 1.1: {x}"))?;
        let mut d = (*desc).Anonymous.Desc_1_1;
        let mut samplers: Vec<D3D12_STATIC_SAMPLER_DESC> = if d.NumStaticSamplers == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(d.pStaticSamplers, d.NumStaticSamplers as usize).to_vec()
        };
        for (index, set) in &e.samplers {
            let n = samplers.len();
            let which: Vec<usize> = match index {
                Some(i) if (*i as usize) < n => vec![*i as usize],
                Some(i) => return Err(format!("static sampler {i}: the root signature has {n}")),
                None => (0..n).collect(),
            };
            for i in which {
                let s = &mut samplers[i];
                match set {
                    SamplerSet::Filter(v) => s.Filter = D3D12_FILTER(*v as i32),
                    SamplerSet::Address(a) => {
                        let m = |v: u32| D3D12_TEXTURE_ADDRESS_MODE(v as i32);
                        a[0].iter().for_each(|v| s.AddressU = m(*v));
                        a[1].iter().for_each(|v| s.AddressV = m(*v));
                        a[2].iter().for_each(|v| s.AddressW = m(*v));
                    }
                    SamplerSet::Bias(v) => s.MipLODBias = *v,
                    SamplerSet::Aniso(v) => s.MaxAnisotropy = *v,
                    SamplerSet::Compare(v) => s.ComparisonFunc = D3D12_COMPARISON_FUNC(*v as i32),
                    SamplerSet::Border(v) => s.BorderColor = D3D12_STATIC_BORDER_COLOR(*v as i32),
                    SamplerSet::MinLod(v) => s.MinLOD = *v,
                    SamplerSet::MaxLod(v) => s.MaxLOD = *v,
                }
            }
        }
        d.Flags = D3D12_ROOT_SIGNATURE_FLAGS(e.new_flags(d.Flags.0 as u32) as i32);
        d.NumStaticSamplers = samplers.len() as u32;
        d.pStaticSamplers = if samplers.is_empty() {
            std::ptr::null()
        } else {
            samplers.as_ptr()
        };
        let versioned = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
            Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 { Desc_1_1: d },
        };
        let (mut out, mut error): (Option<ID3DBlob>, Option<ID3DBlob>) = (None, None);
        D3D12SerializeVersionedRootSignature(&versioned, &mut out, Some(&mut error)).map_err(|x| {
            let text = error.as_ref().map_or(String::new(), |b| {
                String::from_utf8_lossy(std::slice::from_raw_parts(
                    b.GetBufferPointer().cast::<u8>(),
                    b.GetBufferSize(),
                ))
                .into_owned()
            });
            format!("the root signature is not made again: {x} {text}")
        })?;
        let out = out.ok_or("no blob")?;
        Ok(std::slice::from_raw_parts(out.GetBufferPointer().cast::<u8>(), out.GetBufferSize()).to_vec())
    }
}

/// The parameter of `blob`'s root UAV at `register` of `space`, and `blob`
/// with one added last where it has none (`None`: as it was).
pub fn add_root_uav(blob: &[u8], register: u32, space: u32) -> Result<(Option<Vec<u8>>, u32), String> {
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    use windows::Win32::Graphics::Direct3D12::*;
    // SAFETY: as in `edit_root_blob`: the deserializer owns what it hands
    // out, the serializer copies what it is given.
    unsafe {
        let de = deserializer(blob).map_err(|x| format!("the root signature is not read: {x}"))?;
        let desc = de
            .GetRootSignatureDescAtVersion(D3D_ROOT_SIGNATURE_VERSION_1_1)
            .map_err(|x| format!("not as version 1.1: {x}"))?;
        let mut d = (*desc).Anonymous.Desc_1_1;
        let mut params: Vec<D3D12_ROOT_PARAMETER1> = if d.NumParameters == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(d.pParameters, d.NumParameters as usize).to_vec()
        };
        let there = params.iter().position(|p| {
            p.ParameterType == D3D12_ROOT_PARAMETER_TYPE_UAV
                && p.Anonymous.Descriptor.ShaderRegister == register
                && p.Anonymous.Descriptor.RegisterSpace == space
        });
        if let Some(param) = there {
            return Ok((None, param as u32));
        }
        params.push(D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                    ShaderRegister: register,
                    RegisterSpace: space,
                    // As the host's own (`pipeline::host`).
                    Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        });
        d.NumParameters = params.len() as u32;
        d.pParameters = params.as_ptr();
        let versioned = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
            Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 { Desc_1_1: d },
        };
        let (mut out, mut error): (Option<ID3DBlob>, Option<ID3DBlob>) = (None, None);
        D3D12SerializeVersionedRootSignature(&versioned, &mut out, Some(&mut error)).map_err(|x| {
            let text = error.as_ref().map_or(String::new(), |b| {
                String::from_utf8_lossy(std::slice::from_raw_parts(
                    b.GetBufferPointer().cast::<u8>(),
                    b.GetBufferSize(),
                ))
                .into_owned()
            });
            format!("the root signature is not made again: {x} {text}")
        })?;
        let out = out.ok_or("no blob")?;
        let bytes = std::slice::from_raw_parts(out.GetBufferPointer().cast::<u8>(), out.GetBufferSize()).to_vec();
        Ok((Some(bytes), params.len() as u32 - 1))
    }
}

/// All the experiments of a run.
#[derive(Clone, Debug, Default)]
pub struct Tweaks {
    pub pso: Vec<PsoEdit>,
    pub root: Vec<RootEdit>,
    pub sampler: Vec<SamplerEdit>,
}

impl Tweaks {
    pub fn parse(pso: &[String], root: &[String], sampler: &[String]) -> Result<Tweaks, String> {
        Ok(Tweaks {
            pso: pso.iter().map(|t| PsoEdit::parse(t)).collect::<Result<_, _>>()?,
            root: root.iter().map(|t| RootEdit::parse(t)).collect::<Result<_, _>>()?,
            sampler: sampler.iter().map(|t| SamplerEdit::parse(t)).collect::<Result<_, _>>()?,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.pso.is_empty() && self.root.is_empty() && self.sampler.is_empty()
    }

    /// A sampler descriptor (52 bytes) as the edits of its slot leave it.
    pub fn sampler_slot(&self, slot: u32, desc: &mut [u8]) -> bool {
        let mut changed = false;
        for e in self.sampler.iter().filter(|e| e.holds(slot)) {
            for s in &e.sets {
                s.put(desc);
                changed = true;
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::wire::Blob;

    fn plain(kind: i32, data: Vec<u8>) -> Part {
        Part::Plain { kind, data: Blob(data) }
    }

    fn int(parts: &[Part], kind: i32, at: usize) -> u32 {
        let Some(Part::Plain { data, .. }) = parts.iter().find(|p| matches!(p, Part::Plain { kind: k, .. } if *k == kind)) else {
            panic!("no part {kind}");
        };
        u32::from_le_bytes(data.0[at..at + 4].try_into().unwrap())
    }

    #[test]
    fn specs_are_split_at_the_last_colon_before_the_first_equals() {
        let (s, p) = split("victory: argument clamp:depth.func=always,depth.write=0").unwrap();
        assert_eq!(s, "victory: argument clamp");
        assert_eq!(p, [("depth.func".into(), "always".into()), ("depth.write".into(), "0".into())]);
        assert!(split("depth.func=1").is_err(), "no selector");
        assert!(split("12:depth.func").is_err(), "no value");
    }

    #[test]
    fn selectors_name_pipelines() {
        let hashes = vec!["a1b2c3d4e5f60718".to_owned()];
        assert!(Select::parse("*").matches_pipeline(1, "x", &[]));
        assert!(Select::parse("12").matches_pipeline(12, "x", &[]));
        assert!(!Select::parse("12").matches_pipeline(13, "x", &[]));
        assert!(Select::parse("glass").matches_pipeline(1, "the glass pass", &[]));
        assert!(Select::parse("b2c3").matches_pipeline(1, "x", &hashes));
        assert!(Select::parse("name=12").matches_pipeline(1, "pass 12", &[]));
    }

    #[test]
    fn an_edit_may_be_for_some_draws_alone() {
        let e = PsoEdit::parse("glass@193:18..20:depth.func=always").unwrap();
        assert_eq!((e.select, e.at), (Select::Text("glass".into()), Some((193, 18, 20))));
        assert_eq!(PsoEdit::parse("12@7:3:depth.func=never").unwrap().at, Some((7, 3, 3)));
        assert_eq!(PsoEdit::parse("12:depth.func=never").unwrap().at, None);
        assert!(PsoEdit::parse("12@7:5..3:depth.func=never").is_err());
    }

    #[test]
    fn depth_state_is_changed() {
        let edit = PsoEdit::parse("*:depth.func=always,depth.write=zero,stencil.enable=1,stencil.write_mask=0x0f").unwrap();
        let mut state = default_of(11);
        // Less, writes depth.
        assert_eq!(state[8], 2);
        state[17] = 0xff;
        let parts = vec![Part::Root { root: 3 }, plain(11, state)];
        let (out, changes) = edit.apply(&parts).unwrap();
        assert_eq!(int(&out, 11, 8), 8);
        assert_eq!(int(&out, 11, 4), 0);
        assert_eq!(int(&out, 11, 12), 1);
        let Part::Plain { data, .. } = &out[1] else { panic!() };
        assert_eq!(data.0[17], 0x0f);
        assert_eq!(data.0[16], 0xff, "the read mask is as it was");
        assert_eq!(changes.len(), 4, "{changes:?}");
        // The original is untouched.
        assert_eq!(int(&parts, 11, 8), 2);
        // A pipeline with no depth state gets D3D12's default first.
        let (out, _) = PsoEdit::parse("*:depth.func=never").unwrap().apply(&[Part::Root { root: 0 }]).unwrap();
        assert_eq!(int(&out, 11, 8), 1);
        assert_eq!(int(&out, 11, 4), 1, "the other fields are the defaults");
    }

    #[test]
    fn blend_targets_are_set_one_or_all() {
        let blend = default_of(8);
        assert_eq!(blend.len(), 8 + 8 * TARGET);
        let parts = vec![plain(8, blend)];
        let (out, _) = PsoEdit::parse("*:blend.enable=1,blend.src=src_alpha,blend.dst=inv_src_alpha").unwrap().apply(&parts).unwrap();
        for t in 0..8 {
            assert_eq!(int(&out, 8, 8 + t * TARGET), 1);
            assert_eq!(int(&out, 8, 8 + t * TARGET + 8), 5);
            assert_eq!(int(&out, 8, 8 + t * TARGET + 12), 6);
        }
        // One target: the others stay, and independent blend is on so that it counts.
        let (out, changes) = PsoEdit::parse("*:blend[2].write_mask=0").unwrap().apply(&parts).unwrap();
        let Part::Plain { data, .. } = &out[0] else { panic!() };
        assert_eq!(data.0[8 + 2 * TARGET + 36], 0);
        assert_eq!(data.0[8 + TARGET + 36], 0xf);
        assert_eq!(data.0[4], 1);
        assert!(changes.iter().any(|c| c.starts_with("blend.independent")), "{changes:?}");
    }

    #[test]
    fn rasterizer_fields_are_set() {
        let parts = vec![plain(10, default_of(10))];
        let (out, _) = PsoEdit::parse("*:raster.cull=none,raster.fill=wireframe,raster.depth_bias=-5").unwrap().apply(&parts).unwrap();
        assert_eq!(int(&out, 10, 0), 2);
        assert_eq!(int(&out, 10, 4), 1);
        assert_eq!(int(&out, 10, 12) as i32, -5);
        // The second form has the bias as a float, set by its own field.
        let parts = vec![plain(27, default_of(27))];
        let (out, _) = PsoEdit::parse("*:raster.depth_bias_f=0.5").unwrap().apply(&parts).unwrap();
        assert_eq!(f32::from_bits(int(&out, 27, 12)), 0.5);
        assert!(PsoEdit::parse("*:raster.depth_bias_f=0.5").unwrap().apply(&[plain(10, default_of(10))]).is_err(), "another form is not made beside it");
        let (out, _) = PsoEdit::parse("*:raster.depth_bias_f=2").unwrap().apply(&[]).unwrap();
        assert_eq!(f32::from_bits(int(&out, 27, 12)), 2.0, "made in its own form");
    }

    #[test]
    fn bad_specs_say_what_is_wrong() {
        for (spec, text) in [
            ("*:depth.func=sideways", "not one of"),
            ("*:depth.nope=1", "not a state field"),
            ("*:depth.enable=maybe", "not a boolean"),
            ("*:blend[9].src=one", "0..7"),
            ("*:depth.func", "no `=`"),
        ] {
            let e = PsoEdit::parse(spec).unwrap_err();
            assert!(e.contains(text), "{spec}: {e}");
        }
        assert!(SamplerEdit::parse("*:filter=nonsense").is_err());
        assert!(RootEdit::parse("*:flags=nonsense").is_err());
        assert!(RootEdit::parse("*:foo=1").is_err());
    }

    #[test]
    fn compute_pipelines_are_not_edited() {
        let e = PsoEdit::parse("*:depth.func=always").unwrap();
        assert!(e.apply(&[Part::Code { kind: 6, blob: 0 }]).is_err());
    }

    #[test]
    fn sampler_descriptors_are_edited_by_slot() {
        let e = SamplerEdit::parse("2..3:filter=point,address_u=clamp,border=white,min_lod=1.5").unwrap();
        assert!(!e.holds(1) && e.holds(2) && e.holds(3) && !e.holds(4));
        let t = Tweaks {
            sampler: vec![e, SamplerEdit::parse("3:bias=0.25").unwrap()],
            ..Default::default()
        };
        let mut d = [0u8; 52];
        d[0] = 0x15;
        d[4] = 1;
        d[8] = 1;
        assert!(!t.sampler_slot(1, &mut d));
        assert!(t.sampler_slot(3, &mut d));
        let word = |i: usize| u32::from_le_bytes(d[i * 4..i * 4 + 4].try_into().unwrap());
        assert_eq!(word(0), 0, "point");
        assert_eq!(word(1), 3, "address u clamp");
        assert_eq!(word(2), 1, "v as it was");
        assert_eq!(f32::from_bits(word(4)), 0.25);
        assert_eq!(f32::from_bits(word(7)), 1.0, "border white");
        assert_eq!(f32::from_bits(word(11)), 1.5);
    }

    /// A root signature with a static sampler goes through the host's
    /// serializer, is edited, and reads back as edited.
    #[test]
    fn a_root_signature_blob_is_edited() {
        use windows::Win32::Graphics::Direct3D::ID3DBlob;
        use windows::Win32::Graphics::Direct3D12::*;
        let sampler = D3D12_STATIC_SAMPLER_DESC {
            Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
            MaxAnisotropy: 1,
            ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
            MaxLOD: 1000.0,
            ..Default::default()
        };
        let desc = D3D12_ROOT_SIGNATURE_DESC {
            NumStaticSamplers: 1,
            pStaticSamplers: &sampler,
            Flags: D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT,
            ..Default::default()
        };
        let mut blob: Option<ID3DBlob> = None;
        // SAFETY: a description that lives through the call; the blob's own bytes.
        let bytes = unsafe {
            D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None).unwrap();
            let b = blob.unwrap();
            std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize()).to_vec()
        };
        let e = RootEdit::parse("*:flags+=sampler_heap_directly_indexed,flags-=allow_input_assembler_input_layout,sampler[0].filter=point,sampler[0].address_u=clamp").unwrap();
        let edited = edit_root_blob(&bytes, &e).unwrap();
        assert_ne!(edited, bytes);
        // SAFETY: as above.
        unsafe {
            let de = deserializer(&edited).unwrap();
            let d = (*de.GetRootSignatureDescAtVersion(D3D_ROOT_SIGNATURE_VERSION_1_1).unwrap())
                .Anonymous
                .Desc_1_1;
            let s = *d.pStaticSamplers;
            assert_eq!(s.Filter, D3D12_FILTER_MIN_MAG_MIP_POINT);
            assert_eq!(s.AddressU, D3D12_TEXTURE_ADDRESS_MODE_CLAMP);
            assert_eq!(s.AddressV, D3D12_TEXTURE_ADDRESS_MODE_WRAP);
            assert_eq!(d.Flags.0, 0x800);
        }
        let bad = RootEdit::parse("*:sampler[3].filter=point").unwrap();
        assert!(edit_root_blob(&bytes, &bad).unwrap_err().contains("has 1"));
    }

    #[test]
    fn root_flags_and_static_samplers_are_read() {
        let e = RootEdit::parse("*:flags+=sampler_heap_directly_indexed,flags-=allow_input_assembler_input_layout,sampler[1].filter=point,sampler.address=wrap").unwrap();
        assert_eq!(e.new_flags(0x401), 0x800 | 0x400);
        assert_eq!(e.samplers.len(), 2);
        assert_eq!(e.samplers[0].0, Some(1));
        assert_eq!(e.samplers[1].0, None);
        let set = RootEdit::parse("12:flags=0x2|deny_pixel_shader_root_access").unwrap();
        assert_eq!(set.select, Select::Id(12));
        assert_eq!(set.new_flags(0xffff), 0x22);
    }
}
