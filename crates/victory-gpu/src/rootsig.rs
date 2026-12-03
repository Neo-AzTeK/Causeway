//! Root signatures of our own compute shaders, built from the string each
//! shader names in `[RootSignature(...)]` and serialized by D3D12, not taken
//! from the compiled shader. Microsoft's compiler embeds the same signature
//! in the bytecode; Wine's (vkd3d-shader) ignores the attribute and embeds
//! none, so `CreateRootSignature` on its bytecode fails and the pass is
//! lost (the argument clamp, so all indirect execution; detiling; depth
//! conversion). Built once per pass: nothing per frame.
//!
//! Only the subset our strings use: `RootConstants`, root `CBV`/`SRV`/`UAV`,
//! `DescriptorTable` of `CBV`/`SRV`/`UAV`/`Sampler` ranges (`numDescriptors`
//! a count or `unbounded`, `space`), and `StaticSampler` (`filter`,
//! `addressU/V/W`). Version 1.1 with no flags: the defaults the HLSL
//! compiler gives a string without flags.

/// A register class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Class {
    Cbv,
    Srv,
    Uav,
    Sampler,
}

/// One range of a descriptor table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Range {
    pub(crate) class: Class,
    pub(crate) register: u32,
    pub(crate) space: u32,
    /// `None`: unbounded.
    pub(crate) count: Option<u32>,
}

/// A root parameter or a static sampler.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Item {
    Constants { register: u32, space: u32, count: u32 },
    Descriptor { class: Class, register: u32, space: u32 },
    Table(Vec<Range>),
    Sampler { register: u32, space: u32, filter: String, address: [String; 3] },
}

/// The signature string `source` names in `[RootSignature(NAME)]`: the
/// value of its `#define NAME "..."`.
pub(crate) fn named(source: &str) -> Option<&str> {
    let at = source.find("[RootSignature(")? + "[RootSignature(".len();
    let name = source[at..].split(')').next()?.trim();
    let define = format!("#define {name} \"");
    let start = source.find(&define)? + define.len();
    let end = source[start..].find('"')? + start;
    Some(&source[start..end])
}

/// The items of signature string `s`, in order; `Err` names what is not in
/// the subset.
pub(crate) fn parse(s: &str) -> Result<Vec<Item>, String> {
    split_top(s)?.into_iter().map(|part| item(part.trim())).collect()
}

/// `s` cut at the commas outside parentheses.
fn split_top(s: &str) -> Result<Vec<&str>, String> {
    let (mut out, mut depth, mut start) = (Vec::new(), 0i32, 0);
    for (i, c) in s.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        if depth < 0 {
            return Err(format!("unbalanced parentheses in {s:?}"));
        }
    }
    if depth != 0 {
        return Err(format!("unbalanced parentheses in {s:?}"));
    }
    if !s[start..].trim().is_empty() {
        out.push(&s[start..]);
    }
    Ok(out)
}

/// `name(args)`: the name and the arguments cut at top-level commas.
fn call(s: &str) -> Result<(&str, Vec<&str>), String> {
    let open = s.find('(').ok_or_else(|| format!("no arguments in {s:?}"))?;
    let inner = s[open + 1..].strip_suffix(')').ok_or_else(|| format!("no closing parenthesis in {s:?}"))?;
    Ok((s[..open].trim(), split_top(inner)?.into_iter().map(str::trim).collect()))
}

/// `b3`, `t0`, `u12`, `s1`: the class and the number.
fn register(s: &str) -> Result<(Class, u32), String> {
    let class = match s.chars().next() {
        Some('b') => Class::Cbv,
        Some('t') => Class::Srv,
        Some('u') => Class::Uav,
        Some('s') => Class::Sampler,
        _ => return Err(format!("not a register: {s:?}")),
    };
    let n = s[1..].parse().map_err(|_| format!("not a register: {s:?}"))?;
    Ok((class, n))
}

/// The value of `key=value` among `args`.
fn value<'a>(args: &[&'a str], key: &str) -> Option<&'a str> {
    args.iter().find_map(|a| {
        let (k, v) = a.split_once('=')?;
        (k.trim() == key).then(|| v.trim())
    })
}

/// The register among `args` (the one argument without `=`), and its space.
fn place(args: &[&str]) -> Result<(Class, u32, u32), String> {
    let r = args.iter().find(|a| !a.contains('=')).ok_or_else(|| format!("no register in {args:?}"))?;
    let (class, n) = register(r)?;
    let space = value(args, "space").map_or(Ok(0), |v| v.parse().map_err(|_| format!("bad space {v:?}")))?;
    for a in args.iter().filter(|a| a.contains('=')) {
        let key = a.split('=').next().unwrap_or("").trim();
        if !matches!(key, "space" | "numDescriptors" | "num32BitConstants" | "filter" | "addressU" | "addressV" | "addressW") {
            return Err(format!("unsupported argument {a:?}"));
        }
    }
    Ok((class, n, space))
}

fn item(s: &str) -> Result<Item, String> {
    let (name, args) = call(s)?;
    let class_of = |n: &str| match n {
        "CBV" => Some(Class::Cbv),
        "SRV" => Some(Class::Srv),
        "UAV" => Some(Class::Uav),
        "Sampler" => Some(Class::Sampler),
        _ => None,
    };
    match name {
        "RootConstants" => {
            let (class, register, space) = place(&args)?;
            if class != Class::Cbv {
                return Err(format!("root constants in a non-b register: {s:?}"));
            }
            let count = value(&args, "num32BitConstants")
                .ok_or_else(|| format!("no num32BitConstants in {s:?}"))?
                .parse()
                .map_err(|_| format!("bad num32BitConstants in {s:?}"))?;
            Ok(Item::Constants { register, space, count })
        }
        "CBV" | "SRV" | "UAV" => {
            let (class, register, space) = place(&args)?;
            if Some(class) != class_of(name) {
                return Err(format!("register class does not match {name}: {s:?}"));
            }
            Ok(Item::Descriptor { class, register, space })
        }
        "DescriptorTable" => {
            let ranges = args
                .iter()
                .map(|r| {
                    let (kind, a) = call(r)?;
                    let (class, register, space) = place(&a)?;
                    if Some(class) != class_of(kind) {
                        return Err(format!("register class does not match {kind}: {r:?}"));
                    }
                    let count = match value(&a, "numDescriptors") {
                        None => Some(1),
                        Some("unbounded") => None,
                        Some(v) => Some(v.parse().map_err(|_| format!("bad numDescriptors in {r:?}"))?),
                    };
                    Ok(Range { class, register, space, count })
                })
                .collect::<Result<Vec<_>, String>>()?;
            Ok(Item::Table(ranges))
        }
        "StaticSampler" => {
            let (class, register, space) = place(&args)?;
            if class != Class::Sampler {
                return Err(format!("static sampler in a non-s register: {s:?}"));
            }
            let get = |k: &str, default: &str| value(&args, k).unwrap_or(default).to_owned();
            Ok(Item::Sampler {
                register,
                space,
                filter: get("filter", "FILTER_ANISOTROPIC"),
                address: [
                    get("addressU", "TEXTURE_ADDRESS_WRAP"),
                    get("addressV", "TEXTURE_ADDRESS_WRAP"),
                    get("addressW", "TEXTURE_ADDRESS_WRAP"),
                ],
            })
        }
        _ => Err(format!("unsupported root signature item {name:?}")),
    }
}

#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) use host::compile_compute;
#[cfg(windows)]
pub(crate) use host::compute_pipeline;

#[cfg(windows)]
mod host {
    use super::{Class, Item};
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::core::PCSTR;

    fn range_type(c: Class) -> D3D12_DESCRIPTOR_RANGE_TYPE {
        match c {
            Class::Cbv => D3D12_DESCRIPTOR_RANGE_TYPE_CBV,
            Class::Srv => D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
            Class::Uav => D3D12_DESCRIPTOR_RANGE_TYPE_UAV,
            Class::Sampler => D3D12_DESCRIPTOR_RANGE_TYPE_SAMPLER,
        }
    }

    fn filter(name: &str) -> Result<D3D12_FILTER, String> {
        Ok(match name {
            "FILTER_MIN_MAG_MIP_POINT" => D3D12_FILTER_MIN_MAG_MIP_POINT,
            "FILTER_MIN_MAG_MIP_LINEAR" => D3D12_FILTER_MIN_MAG_MIP_LINEAR,
            "FILTER_MIN_MAG_LINEAR_MIP_POINT" => D3D12_FILTER_MIN_MAG_LINEAR_MIP_POINT,
            "FILTER_ANISOTROPIC" => D3D12_FILTER_ANISOTROPIC,
            _ => return Err(format!("unsupported filter {name:?}")),
        })
    }

    fn address(name: &str) -> Result<D3D12_TEXTURE_ADDRESS_MODE, String> {
        Ok(match name {
            "TEXTURE_ADDRESS_WRAP" => D3D12_TEXTURE_ADDRESS_MODE_WRAP,
            "TEXTURE_ADDRESS_MIRROR" => D3D12_TEXTURE_ADDRESS_MODE_MIRROR,
            "TEXTURE_ADDRESS_CLAMP" => D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            "TEXTURE_ADDRESS_BORDER" => D3D12_TEXTURE_ADDRESS_MODE_BORDER,
            _ => return Err(format!("unsupported address mode {name:?}")),
        })
    }

    fn fail(what: String) -> windows::core::Error {
        tracing::warn!("root signature: {what}");
        windows::core::Error::new(windows::Win32::Foundation::E_INVALIDARG, what)
    }

    /// The root signature string `s` describes, made on `device`.
    pub(crate) fn create(device: &ID3D12Device, s: &str) -> windows::core::Result<ID3D12RootSignature> {
        let items = super::parse(s).map_err(fail)?;
        // Ranges first, so the tables can point at them.
        let ranges: Vec<Vec<D3D12_DESCRIPTOR_RANGE1>> = items
            .iter()
            .map(|i| match i {
                Item::Table(r) => r
                    .iter()
                    .map(|r| D3D12_DESCRIPTOR_RANGE1 {
                        RangeType: range_type(r.class),
                        NumDescriptors: r.count.unwrap_or(u32::MAX),
                        BaseShaderRegister: r.register,
                        RegisterSpace: r.space,
                        Flags: D3D12_DESCRIPTOR_RANGE_FLAG_NONE,
                        OffsetInDescriptorsFromTableStart: D3D12_DESCRIPTOR_RANGE_OFFSET_APPEND,
                    })
                    .collect(),
                _ => Vec::new(),
            })
            .collect();
        let mut parameters = Vec::new();
        let mut samplers = Vec::new();
        for (i, item) in items.iter().enumerate() {
            let mut p = D3D12_ROOT_PARAMETER1 { ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL, ..Default::default() };
            match item {
                Item::Constants { register, space, count } => {
                    p.ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
                    p.Anonymous.Constants =
                        D3D12_ROOT_CONSTANTS { ShaderRegister: *register, RegisterSpace: *space, Num32BitValues: *count };
                }
                Item::Descriptor { class, register, space } => {
                    p.ParameterType = match class {
                        Class::Cbv => D3D12_ROOT_PARAMETER_TYPE_CBV,
                        Class::Srv => D3D12_ROOT_PARAMETER_TYPE_SRV,
                        Class::Uav => D3D12_ROOT_PARAMETER_TYPE_UAV,
                        Class::Sampler => return Err(fail("a root sampler descriptor".into())),
                    };
                    p.Anonymous.Descriptor = D3D12_ROOT_DESCRIPTOR1 {
                        ShaderRegister: *register,
                        RegisterSpace: *space,
                        Flags: D3D12_ROOT_DESCRIPTOR_FLAG_NONE,
                    };
                }
                Item::Table(_) => {
                    p.ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
                    p.Anonymous.DescriptorTable = D3D12_ROOT_DESCRIPTOR_TABLE1 {
                        NumDescriptorRanges: ranges[i].len() as u32,
                        pDescriptorRanges: ranges[i].as_ptr(),
                    };
                }
                Item::Sampler { register, space, filter: f, address: a } => {
                    // The HLSL defaults for what the string leaves out.
                    samplers.push(D3D12_STATIC_SAMPLER_DESC {
                        Filter: filter(f).map_err(fail)?,
                        AddressU: address(&a[0]).map_err(fail)?,
                        AddressV: address(&a[1]).map_err(fail)?,
                        AddressW: address(&a[2]).map_err(fail)?,
                        MipLODBias: 0.0,
                        MaxAnisotropy: 16,
                        ComparisonFunc: D3D12_COMPARISON_FUNC_LESS_EQUAL,
                        BorderColor: D3D12_STATIC_BORDER_COLOR_OPAQUE_WHITE,
                        MinLOD: 0.0,
                        MaxLOD: f32::MAX,
                        ShaderRegister: *register,
                        RegisterSpace: *space,
                        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                    });
                    continue;
                }
            }
            parameters.push(p);
        }
        let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
            Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
                Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                    NumParameters: parameters.len() as u32,
                    pParameters: parameters.as_ptr(),
                    NumStaticSamplers: samplers.len() as u32,
                    pStaticSamplers: samplers.as_ptr(),
                    Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
                },
            },
        };
        let (mut blob, mut errors): (Option<ID3DBlob>, Option<ID3DBlob>) = (None, None);
        // SAFETY: the description and every array it points at (`parameters`,
        // `ranges`, `samplers`) live through the call; out pointers ours.
        let made = unsafe { D3D12SerializeVersionedRootSignature(&desc, &mut blob, Some(&mut errors)) };
        if let Err(e) = made {
            if let Some(errors) = errors {
                // SAFETY: the blob's own bytes.
                let text = unsafe {
                    std::slice::from_raw_parts(errors.GetBufferPointer().cast::<u8>(), errors.GetBufferSize())
                };
                tracing::warn!("root signature {s:?}: {}", String::from_utf8_lossy(text));
            }
            return Err(e);
        }
        let blob = blob.ok_or_else(windows::core::Error::empty)?;
        // SAFETY: the serialized signature's own bytes.
        unsafe {
            let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
            device.CreateRootSignature(0, bytes)
        }
    }

    /// Compiles compute shader `source` (entry `main`, `cs_5_1`, `flags`),
    /// whichever compiler the host has: the bytes a pipeline of it is made
    /// from, the same each time with the same compiler. `name` labels the
    /// compiler's messages, which are logged with `label`.
    pub(crate) fn compile_compute(source: &str, name: PCSTR, flags: u32, label: &str) -> windows::core::Result<Vec<u8>> {
        let (mut code, mut errors): (Option<ID3DBlob>, Option<ID3DBlob>) = (None, None);
        // SAFETY: the source and names live through the call; out pointers ours.
        let compiled = unsafe {
            D3DCompile(
                source.as_ptr().cast(),
                source.len(),
                name,
                None,
                None,
                windows::core::s!("main"),
                windows::core::s!("cs_5_1"),
                flags,
                0,
                &mut code,
                Some(&mut errors),
            )
        };
        if let Err(e) = compiled {
            if let Some(errors) = errors {
                // SAFETY: the blob's own bytes.
                let text = unsafe {
                    std::slice::from_raw_parts(errors.GetBufferPointer().cast::<u8>(), errors.GetBufferSize())
                };
                tracing::warn!("{label}: {}", String::from_utf8_lossy(text));
            }
            return Err(e);
        }
        let code = code.ok_or_else(windows::core::Error::empty)?;
        // SAFETY: the blob's own bytes.
        Ok(unsafe { std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize()) }.to_vec())
    }

    /// Compiles compute shader `source` ([`compile_compute`]) and makes its
    /// pipeline with the root signature it names ([`super::named`]).
    pub(crate) fn compute_pipeline(
        device: &ID3D12Device,
        source: &str,
        name: PCSTR,
        flags: u32,
        label: &str,
    ) -> windows::core::Result<(ID3D12RootSignature, ID3D12PipelineState)> {
        let signature = super::named(source).ok_or_else(|| fail(format!("{label}: no named root signature")))?;
        let root = create(device, signature)?;
        let bytes = compile_compute(source, name, flags, label)?;
        // SAFETY: `root` outlives the call.
        let pso = unsafe {
            device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() },
                ..Default::default()
            })?
        };
        Ok((root, pso))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_named_signature_is_found() {
        let src = "#define RS \"UAV(u0)\"\n#define OTHER \"SRV(t0)\"\n[RootSignature(OTHER)]\nvoid main() {}";
        assert_eq!(named(src), Some("SRV(t0)"));
        assert_eq!(named("void main() {}"), None);
    }

    /// Every form our shaders use parses to what it says.
    #[test]
    fn our_signature_forms_parse() {
        assert_eq!(
            parse("RootConstants(num32BitConstants=4, b0), UAV(u0), UAV(u1)").unwrap(),
            [
                Item::Constants { register: 0, space: 0, count: 4 },
                Item::Descriptor { class: Class::Uav, register: 0, space: 0 },
                Item::Descriptor { class: Class::Uav, register: 1, space: 0 },
            ]
        );
        assert_eq!(
            parse("DescriptorTable(SRV(t0, numDescriptors=unbounded)), SRV(t0, space=2), UAV(u0), RootConstants(num32BitConstants=3, b0)")
                .unwrap()[..2],
            [
                Item::Table(vec![Range { class: Class::Srv, register: 0, space: 0, count: None }]),
                Item::Descriptor { class: Class::Srv, register: 0, space: 2 },
            ]
        );
        assert_eq!(
            parse("DescriptorTable(SRV(t0), UAV(u0), SRV(t1))").unwrap(),
            [Item::Table(vec![
                Range { class: Class::Srv, register: 0, space: 0, count: Some(1) },
                Range { class: Class::Uav, register: 0, space: 0, count: Some(1) },
                Range { class: Class::Srv, register: 1, space: 0, count: Some(1) },
            ])]
        );
        assert_eq!(
            parse("StaticSampler(s0, filter=FILTER_MIN_MAG_MIP_LINEAR, addressU=TEXTURE_ADDRESS_CLAMP, addressV=TEXTURE_ADDRESS_CLAMP, addressW=TEXTURE_ADDRESS_CLAMP)")
                .unwrap(),
            [Item::Sampler {
                register: 0,
                space: 0,
                filter: "FILTER_MIN_MAG_MIP_LINEAR".into(),
                address: ["TEXTURE_ADDRESS_CLAMP".into(), "TEXTURE_ADDRESS_CLAMP".into(), "TEXTURE_ADDRESS_CLAMP".into()],
            }]
        );
    }

    /// What is outside the subset is refused by name, not guessed.
    #[test]
    fn what_is_not_in_the_subset_is_refused() {
        assert!(parse("RootFlags(ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT)").is_err());
        assert!(parse("UAV(t0)").is_err(), "class mismatch");
        assert!(parse("SRV(t0, visibility=SHADER_VISIBILITY_PIXEL)").is_err());
        assert!(parse("UAV(u0").is_err());
    }
}
