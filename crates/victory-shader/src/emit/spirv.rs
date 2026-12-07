//! Direct SPIR-V 1.5/1.6 binary emitter for native Vulkan (`victory-gpu::vk`).
//!
//! Emits SPIR-V targeting Vulkan 1.3+ with `PhysicalStorageBuffer64` (direct
//! 64-bit buffer device address pointers, eliminating software page tables)
//! directly from [`crate::ir::Program`], bypassing DXIL and `vkd3d-proton`.
//!
//! Supports:
//! - Multi-block structured control flow (`OpSelectionMerge`, `OpLoopMerge`,
//!   `OpBranch`, `OpBranchConditional`, `OpPhi`)
//! - Core GFX10 SALU, VALU, float math (`GLSL.std.450`), comparisons, and
//!   `v_cndmask_b32`
//! - 64-bit `SMEM` (`s_load_dword*`) and `GLOBAL`/`FLAT` loads, stores, and
//!   32-bit atomics directly over `PhysicalStorageBuffer64`
//! - Workgroup shared memory (`ds_read*`, `ds_write*`, `s_barrier`)

use std::collections::{HashMap, HashSet};

use crate::ShaderError;
use crate::gfx10::{Fields, Operand};
use crate::ir::{EXEC, Exit, Program, Reg, VCC, Value};

// SPIR-V binary header constants (SPIR-V 1.5 / Vulkan 1.3 compatible).
const SPIRV_MAGIC: u32 = 0x0723_0203;
const SPIRV_VERSION_1_5: u32 = 0x0001_0500;
const GENERATOR_ID: u32 = 0;

// SPIR-V opcodes.
const OP_EXTENSION: u16 = 10;
const OP_EXT_INST_IMPORT: u16 = 11;
const OP_EXT_INST: u16 = 12;
const OP_MEMORY_MODEL: u16 = 14;
const OP_ENTRY_POINT: u16 = 15;
const OP_EXECUTION_MODE: u16 = 16;
const OP_CAPABILITY: u16 = 17;
const OP_TYPE_VOID: u16 = 19;
const OP_TYPE_BOOL: u16 = 20;
const OP_TYPE_INT: u16 = 21;
const OP_TYPE_FLOAT: u16 = 22;
const OP_TYPE_VECTOR: u16 = 23;
const OP_TYPE_IMAGE: u16 = 25;
const OP_TYPE_SAMPLER: u16 = 26;
const OP_TYPE_SAMPLED_IMAGE: u16 = 27;
const OP_TYPE_ARRAY: u16 = 28;
const OP_TYPE_STRUCT: u16 = 30;
const OP_TYPE_POINTER: u16 = 32;
const OP_TYPE_FUNCTION: u16 = 33;
const OP_CONSTANT: u16 = 43;
const OP_FUNCTION: u16 = 54;
const OP_FUNCTION_END: u16 = 56;
const OP_VARIABLE: u16 = 59;
const OP_LOAD: u16 = 61;
const OP_STORE: u16 = 62;
const OP_ACCESS_CHAIN: u16 = 65;
const OP_DECORATE: u16 = 71;
const OP_MEMBER_DECORATE: u16 = 72;
const OP_COMPOSITE_CONSTRUCT: u16 = 80;
const OP_COMPOSITE_EXTRACT: u16 = 81;
const OP_SAMPLED_IMAGE: u16 = 86;
const OP_IMAGE_SAMPLE_EXPLICIT_LOD: u16 = 88;
const OP_IMAGE_FETCH: u16 = 95;
const OP_IMAGE_WRITE: u16 = 99;
const OP_CONVERT_F_TO_U: u16 = 109;
const OP_CONVERT_F_TO_S: u16 = 110;
const OP_CONVERT_S_TO_F: u16 = 111;
const OP_CONVERT_U_TO_F: u16 = 112;
const OP_U_CONVERT: u16 = 113;
const OP_CONVERT_U_TO_PTR: u16 = 120;
const OP_BITCAST: u16 = 124;
const OP_F_NEGATE: u16 = 127;
const OP_I_ADD: u16 = 128;
const OP_F_ADD: u16 = 129;
const OP_I_SUB: u16 = 130;
const OP_F_SUB: u16 = 131;
const OP_I_MUL: u16 = 132;
const OP_F_MUL: u16 = 133;
const OP_F_DIV: u16 = 136;
const OP_LOGICAL_NOT: u16 = 168;
const OP_LOGICAL_AND: u16 = 167;
const OP_SELECT: u16 = 169;
const OP_I_EQUAL: u16 = 170;
const OP_I_NOT_EQUAL: u16 = 171;
const OP_U_GREATER_THAN: u16 = 172;
const OP_S_GREATER_THAN: u16 = 173;
const OP_U_GREATER_THAN_EQUAL: u16 = 174;
const OP_S_GREATER_THAN_EQUAL: u16 = 175;
const OP_U_LESS_THAN: u16 = 176;
const OP_S_LESS_THAN: u16 = 177;
const OP_U_LESS_THAN_EQUAL: u16 = 178;
const OP_S_LESS_THAN_EQUAL: u16 = 179;
const OP_F_ORD_EQUAL: u16 = 180;
const OP_F_UNORD_NOT_EQUAL: u16 = 183;
const OP_F_ORD_LESS_THAN: u16 = 184;
const OP_F_ORD_GREATER_THAN: u16 = 186;
const OP_F_ORD_LESS_THAN_EQUAL: u16 = 188;
const OP_F_ORD_GREATER_THAN_EQUAL: u16 = 190;
const OP_SHIFT_RIGHT_LOGICAL: u16 = 194;
const OP_SHIFT_RIGHT_ARITHMETIC: u16 = 195;
const OP_SHIFT_LEFT_LOGICAL: u16 = 196;
const OP_BITWISE_OR: u16 = 197;
const OP_BITWISE_XOR: u16 = 198;
const OP_BITWISE_AND: u16 = 199;
const OP_NOT: u16 = 200;
const OP_BIT_FIELD_S_EXTRACT: u16 = 202;
const OP_BIT_FIELD_U_EXTRACT: u16 = 203;
const OP_BIT_REVERSE: u16 = 204;
const OP_BIT_COUNT: u16 = 205;
const OP_U_MUL_EXTENDED: u16 = 151;
const OP_S_MUL_EXTENDED: u16 = 152;
const OP_CONTROL_BARRIER: u16 = 224;
const OP_ATOMIC_EXCHANGE: u16 = 229;
const OP_ATOMIC_COMPARE_EXCHANGE: u16 = 230;
const OP_ATOMIC_I_ADD: u16 = 234;
const OP_ATOMIC_I_SUB: u16 = 235;
const OP_ATOMIC_S_MIN: u16 = 236;
const OP_ATOMIC_U_MIN: u16 = 237;
const OP_ATOMIC_S_MAX: u16 = 238;
const OP_ATOMIC_U_MAX: u16 = 239;
const OP_ATOMIC_AND: u16 = 240;
const OP_ATOMIC_OR: u16 = 241;
const OP_ATOMIC_XOR: u16 = 242;
const OP_PHI: u16 = 245;
const OP_LOOP_MERGE: u16 = 246;
const OP_SELECTION_MERGE: u16 = 247;
const OP_UNREACHABLE: u16 = 255;
const OP_LABEL: u16 = 248;
const OP_BRANCH: u16 = 249;
const OP_BRANCH_CONDITIONAL: u16 = 250;
const OP_RETURN: u16 = 253;
const OP_GROUP_NON_UNIFORM_BROADCAST_FIRST: u16 = 338;
const OP_GROUP_NON_UNIFORM_SHUFFLE: u16 = 345;

// Capabilities.
const CAP_SHADER: u32 = 1;
const CAP_INT64: u32 = 11;
const CAP_GROUP_NON_UNIFORM: u32 = 61;
const CAP_GROUP_NON_UNIFORM_BALLOT: u32 = 64;
const CAP_GROUP_NON_UNIFORM_SHUFFLE: u32 = 65;
const CAP_MESH_SHADING_EXT: u32 = 5283;
const CAP_PHYSICAL_STORAGE_BUFFER_ADDRESSES: u32 = 5347;

// Addressing / Memory models.
const ADDR_PHYSICAL_STORAGE_BUFFER_64: u32 = 5348;
const MEM_GLSL450: u32 = 1;

// Execution models / modes.
const EXEC_VERTEX: u32 = 0;
const EXEC_FRAGMENT: u32 = 4;
const EXEC_GLCOMPUTE: u32 = 5;
const EXEC_MESH_EXT: u32 = 5365;
const MODE_ORIGIN_UPPER_LEFT: u32 = 7;
const MODE_LOCAL_SIZE: u32 = 17;
const MODE_OUTPUT_VERTICES: u32 = 26;
const MODE_OUTPUT_PRIMITIVES_EXT: u32 = 5270;
const MODE_OUTPUT_TRIANGLES_EXT: u32 = 5298;

// Storage classes.
const SC_UNIFORM_CONSTANT: u32 = 0;
const SC_INPUT: u32 = 1;
const SC_OUTPUT: u32 = 3;
const SC_WORKGROUP: u32 = 4;
const SC_PUSH_CONSTANT: u32 = 9;
const SC_PHYSICAL_STORAGE_BUFFER: u32 = 5349;

// Decorations.
const DEC_BLOCK: u32 = 2;
const DEC_ARRAY_STRIDE: u32 = 6;
const DEC_BUILTIN: u32 = 11;
const DEC_FLAT: u32 = 14;
const DEC_LOCATION: u32 = 30;
const DEC_BINDING: u32 = 33;
const DEC_DESCRIPTOR_SET: u32 = 34;
const DEC_OFFSET: u32 = 35;

// BuiltIns.
const BUILTIN_POSITION: u32 = 0;
const BUILTIN_FRAG_COORD: u32 = 15;
const BUILTIN_WORKGROUP_ID: u32 = 26;
const BUILTIN_LOCAL_INVOCATION_ID: u32 = 27;
const BUILTIN_SUBGROUP_LOCAL_INVOCATION_ID: u32 = 41;
const BUILTIN_VERTEX_INDEX: u32 = 42;
const BUILTIN_INSTANCE_INDEX: u32 = 43;

// Memory operands / scopes / semantics.
const MEM_OP_ALIGNED: u32 = 0x2;
const SCOPE_DEVICE: u32 = 1;
const SCOPE_WORKGROUP: u32 = 2;
const SCOPE_SUBGROUP: u32 = 3;
const SEM_NONE: u32 = 0x0;
const SEM_ACQ_REL_WORKGROUP: u32 = 0x0008 | 0x0100;

// GLSL.std.450 opcodes.
const GLSL_ROUND_EVEN: u32 = 2;
const GLSL_TRUNC: u32 = 3;
const GLSL_FABS: u32 = 4;
const GLSL_SABS: u32 = 5;
const GLSL_FLOOR: u32 = 8;
const GLSL_CEIL: u32 = 9;
const GLSL_FRACT: u32 = 10;
const GLSL_SIN: u32 = 13;
const GLSL_COS: u32 = 14;
const GLSL_EXP2: u32 = 28;
const GLSL_LOG2: u32 = 30;
const GLSL_SQRT: u32 = 31;
const GLSL_INVERSE_SQRT: u32 = 32;
const GLSL_FMIN: u32 = 37;
const GLSL_UMIN: u32 = 38;
const GLSL_SMIN: u32 = 39;
const GLSL_FMAX: u32 = 40;
const GLSL_UMAX: u32 = 41;
const GLSL_SMAX: u32 = 42;
const GLSL_FMA: u32 = 50;
const GLSL_PACK_HALF_2X16: u32 = 58;
const GLSL_UNPACK_HALF_2X16: u32 = 62;
const GLSL_FIND_LSB: u32 = 73;
const GLSL_FIND_SMSB: u32 = 74;
const GLSL_FIND_UMSB: u32 = 75;

/// Low-level SPIR-V binary module builder with section separation and ID
/// deduplication.
#[derive(Debug, Default)]
pub struct SpirvBuilder {
    next_id: u32,
    capabilities: Vec<u32>,
    extensions: Vec<u32>,
    ext_imports: Vec<u32>,
    memory_model: Vec<u32>,
    entry_points: Vec<u32>,
    exec_modes: Vec<u32>,
    decorations: Vec<u32>,
    types_consts: Vec<u32>,
    globals: Vec<u32>,
    functions: Vec<u32>,
    t_void: Option<u32>,
    t_bool: Option<u32>,
    t_u32: Option<u32>,
    t_i32: Option<u32>,
    t_u64: Option<u32>,
    t_f32: Option<u32>,
    t_v3u32: Option<u32>,
    t_ptr_bda_u32: Option<u32>,
    glsl_ext: Option<u32>,
    consts_u32: HashMap<u32, u32>,
    consts_u64: HashMap<u64, u32>,
    consts_f32: HashMap<u32, u32>,
    bool_as_u32: HashMap<u32, u32>,
}

fn push_inst(buf: &mut Vec<u32>, op: u16, operands: &[u32]) {
    let words = (operands.len() + 1) as u32;
    buf.push((words << 16) | u32::from(op));
    buf.extend_from_slice(operands);
}

fn encode_string(s: &str) -> Vec<u32> {
    let bytes = s.as_bytes();
    let mut words = Vec::with_capacity(bytes.len() / 4 + 1);
    let mut i = 0;
    while i < bytes.len() {
        let mut w = 0u32;
        for b in 0..4 {
            if i + b < bytes.len() {
                w |= u32::from(bytes[i + b]) << (b * 8);
            }
        }
        words.push(w);
        i += 4;
    }
    if bytes.len().is_multiple_of(4) {
        words.push(0);
    }
    words
}

impl SpirvBuilder {
    pub fn new() -> Self {
        let mut b = Self { next_id: 1, ..Self::default() };
        push_inst(&mut b.capabilities, OP_CAPABILITY, &[CAP_SHADER]);
        push_inst(&mut b.capabilities, OP_CAPABILITY, &[CAP_INT64]);
        push_inst(&mut b.capabilities, OP_CAPABILITY, &[CAP_GROUP_NON_UNIFORM]);
        push_inst(&mut b.capabilities, OP_CAPABILITY, &[CAP_GROUP_NON_UNIFORM_BALLOT]);
        push_inst(&mut b.capabilities, OP_CAPABILITY, &[CAP_GROUP_NON_UNIFORM_SHUFFLE]);
        push_inst(&mut b.capabilities, OP_CAPABILITY, &[CAP_PHYSICAL_STORAGE_BUFFER_ADDRESSES]);
        let ext = encode_string("SPV_KHR_physical_storage_buffer");
        push_inst(&mut b.extensions, OP_EXTENSION, &ext);
        let glsl = b.alloc_id();
        let mut ops = vec![glsl];
        ops.extend(encode_string("GLSL.std.450"));
        push_inst(&mut b.ext_imports, OP_EXT_INST_IMPORT, &ops);
        b.glsl_ext = Some(glsl);
        push_inst(&mut b.memory_model, OP_MEMORY_MODEL, &[ADDR_PHYSICAL_STORAGE_BUFFER_64, MEM_GLSL450]);
        b
    }

    pub fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn t_void(&mut self) -> u32 {
        if let Some(id) = self.t_void {
            return id;
        }
        let id = self.alloc_id();
        push_inst(&mut self.types_consts, OP_TYPE_VOID, &[id]);
        self.t_void = Some(id);
        id
    }

    pub fn t_bool(&mut self) -> u32 {
        if let Some(id) = self.t_bool {
            return id;
        }
        let id = self.alloc_id();
        push_inst(&mut self.types_consts, OP_TYPE_BOOL, &[id]);
        self.t_bool = Some(id);
        id
    }

    pub fn t_u32(&mut self) -> u32 {
        if let Some(id) = self.t_u32 {
            return id;
        }
        let id = self.alloc_id();
        push_inst(&mut self.types_consts, OP_TYPE_INT, &[id, 32, 0]);
        self.t_u32 = Some(id);
        id
    }

    pub fn t_i32(&mut self) -> u32 {
        if let Some(id) = self.t_i32 {
            return id;
        }
        let id = self.alloc_id();
        push_inst(&mut self.types_consts, OP_TYPE_INT, &[id, 32, 1]);
        self.t_i32 = Some(id);
        id
    }

    pub fn t_u64(&mut self) -> u32 {
        if let Some(id) = self.t_u64 {
            return id;
        }
        let id = self.alloc_id();
        push_inst(&mut self.types_consts, OP_TYPE_INT, &[id, 64, 0]);
        self.t_u64 = Some(id);
        id
    }

    pub fn t_f32(&mut self) -> u32 {
        if let Some(id) = self.t_f32 {
            return id;
        }
        let id = self.alloc_id();
        push_inst(&mut self.types_consts, OP_TYPE_FLOAT, &[id, 32]);
        self.t_f32 = Some(id);
        id
    }

    pub fn t_v3u32(&mut self) -> u32 {
        if let Some(id) = self.t_v3u32 {
            return id;
        }
        let u32_t = self.t_u32();
        let id = self.alloc_id();
        push_inst(&mut self.types_consts, OP_TYPE_VECTOR, &[id, u32_t, 3]);
        self.t_v3u32 = Some(id);
        id
    }

    pub fn t_ptr_bda_u32(&mut self) -> u32 {
        if let Some(id) = self.t_ptr_bda_u32 {
            return id;
        }
        let u32_t = self.t_u32();
        let id = self.alloc_id();
        push_inst(&mut self.types_consts, OP_TYPE_POINTER, &[id, SC_PHYSICAL_STORAGE_BUFFER, u32_t]);
        self.t_ptr_bda_u32 = Some(id);
        id
    }

    pub fn c_u32(&mut self, val: u32) -> u32 {
        if let Some(&id) = self.consts_u32.get(&val) {
            return id;
        }
        let ty = self.t_u32();
        let id = self.alloc_id();
        push_inst(&mut self.types_consts, OP_CONSTANT, &[ty, id, val]);
        self.consts_u32.insert(val, id);
        id
    }

    pub fn c_u64(&mut self, val: u64) -> u32 {
        if let Some(&id) = self.consts_u64.get(&val) {
            return id;
        }
        let ty = self.t_u64();
        let id = self.alloc_id();
        push_inst(&mut self.types_consts, OP_CONSTANT, &[ty, id, val as u32, (val >> 32) as u32]);
        self.consts_u64.insert(val, id);
        id
    }

    pub fn c_f32(&mut self, val: f32) -> u32 {
        let bits = val.to_bits();
        if let Some(&id) = self.consts_f32.get(&bits) {
            return id;
        }
        let ty = self.t_f32();
        let id = self.alloc_id();
        push_inst(&mut self.types_consts, OP_CONSTANT, &[ty, id, bits]);
        self.consts_f32.insert(bits, id);
        id
    }

    pub fn finish(&self) -> Vec<u32> {
        let mut out = Vec::with_capacity(
            5 + self.capabilities.len()
                + self.extensions.len()
                + self.ext_imports.len()
                + self.memory_model.len()
                + self.entry_points.len()
                + self.exec_modes.len()
                + self.decorations.len()
                + self.types_consts.len()
                + self.globals.len()
                + self.functions.len(),
        );
        out.extend_from_slice(&[SPIRV_MAGIC, SPIRV_VERSION_1_5, GENERATOR_ID, self.next_id, 0]);
        out.extend_from_slice(&self.capabilities);
        out.extend_from_slice(&self.extensions);
        out.extend_from_slice(&self.ext_imports);
        out.extend_from_slice(&self.memory_model);
        out.extend_from_slice(&self.entry_points);
        out.extend_from_slice(&self.exec_modes);
        out.extend_from_slice(&self.decorations);
        out.extend_from_slice(&self.types_consts);
        out.extend_from_slice(&self.globals);
        out.extend_from_slice(&self.functions);
        out
    }

    pub fn finish_bytes(&self) -> Vec<u8> {
        let words = self.finish();
        let mut bytes = Vec::with_capacity(words.len() * 4);
        for w in words {
            bytes.extend_from_slice(&w.to_le_bytes());
        }
        bytes
    }
}

/// A compiled native Vulkan SPIR-V shader.
#[derive(Debug, Clone)]
pub struct SpirvShader {
    pub words: Vec<u32>,
    pub local_size: [u32; 3],
    pub push_constant_dwords: u32,
    /// Required subgroup size (32 or 64) when `VK_EXT_subgroup_size_control`
    /// is available on the Vulkan device.
    pub required_subgroup_size: Option<u32>,
}

impl SpirvShader {
    pub fn as_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.words.len() * 4);
        for &w in &self.words {
            out.extend_from_slice(&w.to_le_bytes());
        }
        out
    }
}

/// Evaluates an inline GFX10 constant operand code to its 32-bit bit pattern.
fn inline_const(code: u8) -> Option<u32> {
    match code {
        128..=192 => Some(u32::from(code - 128)),
        193..=208 => Some((-((code - 192) as i32)) as u32),
        240 => Some(0.5f32.to_bits()),
        241 => Some((-0.5f32).to_bits()),
        242 => Some(1.0f32.to_bits()),
        243 => Some((-1.0f32).to_bits()),
        244 => Some(2.0f32.to_bits()),
        245 => Some((-2.0f32).to_bits()),
        246 => Some(4.0f32.to_bits()),
        247 => Some((-4.0f32).to_bits()),
        248 => Some((1.0f32 / (2.0 * std::f32::consts::PI)).to_bits()),
        _ => None,
    }
}

/// Computes immediate post-dominator / merge target for a conditional branch
/// block `bi` using simple CFG reachability (selection merge) or loop header
/// detection (loop merge when a back-edge returns to `bi`).
struct CfgMerges {
    /// Loop headers: block -> `(merge_block, continue_block)`.
    loops: HashMap<usize, (usize, usize)>,
    /// Selection headers: block -> `merge_block`.
    selections: HashMap<usize, usize>,
    /// Immediate dominator per block (`usize::MAX` for unreachable).
    idom: Vec<usize>,
    /// Immediate post-dominator per block in the forward CFG (`n` = virtual exit).
    ipdom: Vec<usize>,
}

fn dominates(idom: &[usize], rpo_pos: &[usize], a: usize, mut b: usize) -> bool {
    if rpo_pos[a] == usize::MAX || rpo_pos[b] == usize::MAX {
        return false;
    }
    while rpo_pos[b] > rpo_pos[a] {
        let p = idom[b];
        if p == b || p == usize::MAX {
            return false;
        }
        b = p;
    }
    b == a
}

fn compute_rpo(program: &Program) -> (Vec<usize>, Vec<usize>) {
    let n = program.blocks.len();
    let mut visited = vec![false; n];
    let mut post = Vec::with_capacity(n);
    fn dfs(program: &Program, b: usize, visited: &mut [bool], post: &mut Vec<usize>) {
        if visited[b] {
            return;
        }
        visited[b] = true;
        for succ in program.blocks[b].exit.successors() {
            dfs(program, succ, visited, post);
        }
        post.push(b);
    }
    if n > 0 {
        dfs(program, 0, &mut visited, &mut post);
    }
    post.reverse();
    let mut pos = vec![usize::MAX; n];
    for (idx, &b) in post.iter().enumerate() {
        pos[b] = idx;
    }
    (post, pos)
}

fn analyze_cfg_merges(program: &Program, rpo: &[usize], rpo_pos: &[usize]) -> CfgMerges {
    let n = program.blocks.len();
    let mut loops = HashMap::new();
    let mut selections = HashMap::new();
    if n <= 1 {
        return CfgMerges {
            loops,
            selections,
            idom: vec![0; n],
            ipdom: vec![n; n + 1],
        };
    }

    // Compute immediate dominators (Cooper-Harvey-Kennedy) from block 0.
    let mut idom = vec![usize::MAX; n];
    idom[0] = 0;
    let intersect_dom = |mut b1: usize, mut b2: usize, idom: &[usize]| -> usize {
        while b1 != b2 {
            while rpo_pos[b1] > rpo_pos[b2] {
                b1 = idom[b1];
            }
            while rpo_pos[b2] > rpo_pos[b1] {
                b2 = idom[b2];
            }
        }
        b1
    };
    let mut dom_changed = true;
    while dom_changed {
        dom_changed = false;
        for &b in rpo.iter().skip(1) {
            let mut new_idom = usize::MAX;
            for &p in &program.blocks[b].preds {
                if rpo_pos[p] != usize::MAX && idom[p] != usize::MAX {
                    new_idom = if new_idom == usize::MAX {
                        p
                    } else {
                        intersect_dom(p, new_idom, &idom)
                    };
                }
            }
            if new_idom != usize::MAX && idom[b] != new_idom {
                idom[b] = new_idom;
                dom_changed = true;
            }
        }
    }

    // Compute forward-CFG immediate post-dominators (Cooper-Harvey-Kennedy)
    // using a virtual EXIT node at index `n` for blocks with no forward successors.
    let mut fwd_succs: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &b in rpo {
        for s in program.blocks[b].exit.successors() {
            if rpo_pos[s] > rpo_pos[b] {
                fwd_succs[b].push(s);
            }
        }
        if matches!(program.blocks[b].exit, Exit::End | Exit::Indirect) {
            fwd_succs[b].push(n);
        }
    }
    let mut post_pos = vec![usize::MAX; n + 1];
    post_pos[n] = 0;
    let mut rev_rpo: Vec<usize> = Vec::with_capacity(n + 1);
    rev_rpo.push(n);
    for (idx, &b) in rpo.iter().rev().enumerate() {
        post_pos[b] = idx + 1;
        rev_rpo.push(b);
    }
    let mut ipdom = vec![usize::MAX; n + 1];
    ipdom[n] = n;
    let intersect_pdom = |mut b1: usize, mut b2: usize, ipdom: &[usize]| -> usize {
        while b1 != b2 {
            if b1 >= post_pos.len() || b2 >= post_pos.len() {
                return n;
            }
            while post_pos[b1] > post_pos[b2] {
                b1 = ipdom[b1];
                if b1 >= post_pos.len() {
                    return n;
                }
            }
            while post_pos[b2] > post_pos[b1] {
                b2 = ipdom[b2];
                if b2 >= post_pos.len() {
                    return n;
                }
            }
        }
        b1
    };
    let mut changed = true;
    while changed {
        changed = false;
        for &b in &rev_rpo[1..] {
            let mut new_ipdom = usize::MAX;
            for &s in &fwd_succs[b] {
                if ipdom[s] != usize::MAX {
                    new_ipdom = if new_ipdom == usize::MAX {
                        s
                    } else {
                        intersect_pdom(s, new_ipdom, &ipdom)
                    };
                }
            }
            if new_ipdom != usize::MAX && ipdom[b] != new_ipdom {
                ipdom[b] = new_ipdom;
                changed = true;
            }
        }
    }

    // Identify natural loop headers: block `h` has a reachable predecessor `p` with `rpo_pos[p] >= rpo_pos[h]`.
    for &h in rpo {
        let blk = &program.blocks[h];
        let back_preds: Vec<usize> = blk
            .preds
            .iter()
            .copied()
            .filter(|&p| rpo_pos[p] != usize::MAX && rpo_pos[p] >= rpo_pos[h] && dominates(&idom, rpo_pos, h, p))
            .collect();
        if !back_preds.is_empty() {
            let continue_blk = *back_preds.iter().max_by_key(|&&p| rpo_pos[p]).unwrap();
            let mut in_loop = HashSet::new();
            let mut stack = vec![continue_blk];
            while let Some(cur) = stack.pop() {
                if in_loop.insert(cur) && cur != h {
                    for &p in &program.blocks[cur].preds {
                        if rpo_pos[p] != usize::MAX && rpo_pos[p] >= rpo_pos[h] {
                            stack.push(p);
                        }
                    }
                }
            }
            let mut merge = usize::MAX;
            for &b in &in_loop {
                for s in program.blocks[b].exit.successors() {
                    if !in_loop.contains(&s) && rpo_pos[s] > rpo_pos[h] {
                        merge = if merge == usize::MAX {
                            s
                        } else {
                            intersect_pdom(s, merge, &ipdom)
                        };
                    }
                }
            }
            if merge < n && merge != h && merge != continue_blk {
                let mut merge = merge;
                loop {
                    let mut expanded = merge;
                    'expand: for &b in rpo {
                        if rpo_pos[b] >= rpo_pos[h]
                            && rpo_pos[b] < rpo_pos[expanded]
                            && dominates(&idom, rpo_pos, h, b)
                        {
                            for s in program.blocks[b].exit.successors() {
                                if rpo_pos[s] > rpo_pos[b]
                                    && ipdom[s] != usize::MAX
                                    && !in_loop.contains(&s)
                                    && (!dominates(&idom, rpo_pos, h, s) || rpo_pos[s] >= rpo_pos[expanded])
                                {
                                    expanded = intersect_pdom(s, expanded, &ipdom);
                                    if expanded >= n {
                                        break 'expand;
                                    }
                                }
                            }
                        }
                    }
                    if expanded == merge || expanded >= n {
                        merge = expanded;
                        break;
                    }
                    merge = expanded;
                }
                if merge < n && merge != h && merge != continue_blk {
                    loops.insert(h, (merge, continue_blk));
                }
            }
        }
    }

    let loop_continues: HashSet<usize> = loops.values().map(|&(_, cont)| cont).collect();

    // Innermost-loop-only selection post-dominator: inside a loop `lh` whose
    // merge `lm` is directly dominated by `lh`, a branch to `lm` (break) or
    // `cont` (continue) is a structured loop exit of that innermost loop and
    // does not force an enclosing in-loop selection to merge outside the loop.
    let sel_ipdom = if loops.is_empty() {
        ipdom.clone()
    } else {
        let mut sel_succs: Vec<Vec<usize>> = vec![Vec::new(); n + 1];
        for &b in rpo {
            let innermost = loops
                .iter()
                .filter(|&(&lh, &(lm, _))| {
                    lh != b
                        && dominates(&idom, rpo_pos, lh, b)
                        && (lm >= n || (rpo_pos[b] < rpo_pos[lm] && !dominates(&idom, rpo_pos, lm, b)))
                })
                .max_by_key(|&(&lh, _)| rpo_pos[lh])
                .map(|(&lh, &(lm, cont))| (lh, lm, cont));
            for &s in &fwd_succs[b] {
                if s < n
                    && let Some((lh, lm, cont)) = innermost
                    && (s == cont || (s == lm && lm < n && dominates(&idom, rpo_pos, lh, lm)))
                {
                    continue;
                }
                sel_succs[b].push(s);
            }
            if sel_succs[b].is_empty() {
                sel_succs[b].push(n);
            }
        }
        let mut sipdom = vec![usize::MAX; n + 1];
        sipdom[n] = n;
        let mut changed = true;
        while changed {
            changed = false;
            for &b in &rev_rpo[1..] {
                let mut new_ipdom = usize::MAX;
                for &s in &sel_succs[b] {
                    if sipdom[s] != usize::MAX {
                        new_ipdom = if new_ipdom == usize::MAX {
                            s
                        } else {
                            intersect_pdom(s, new_ipdom, &sipdom)
                        };
                    }
                }
                if new_ipdom != usize::MAX && sipdom[b] != new_ipdom {
                    sipdom[b] = new_ipdom;
                    changed = true;
                }
            }
        }
        sipdom
    };

    // Identify selection headers: conditional branch blocks that are not loop headers
    // or loop back-edge continue blocks.
    for &bi in rpo {
        if loops.contains_key(&bi) || loop_continues.contains(&bi) {
            continue;
        }
        if let Exit::Branch { .. } = program.blocks[bi].exit {
            let sm = sel_ipdom[bi];
            let merge = if sm < n && sm != bi && dominates(&idom, rpo_pos, bi, sm) {
                sm
            } else {
                ipdom[bi]
            };
            if merge < n && merge != bi {
                selections.insert(bi, merge);
            }
        }
    }
    CfgMerges { loops, selections, idom, ipdom }
}

/// Shader stage for direct SPIR-V emission over `PhysicalStorageBuffer64`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpirvStage {
    Compute { local_size: [u32; 3] },
    Vertex,
    Pixel,
    Mesh {
        local_size: [u32; 3],
        max_vertices: u32,
        max_primitives: u32,
    },
}

/// Emits a GFX10 compute [`Program`] directly to SPIR-V 1.5 using
/// `PhysicalStorageBuffer64` for 64-bit memory accesses and push constants
/// `[u32; 16]` for user SGPRs `s0..s15`.
pub fn emit_compute_bda(program: &Program, local_size: [u32; 3]) -> Result<SpirvShader, ShaderError> {
    emit_stage_bda(program, SpirvStage::Compute { local_size })
}

/// Emits a GFX10 vertex [`Program`] directly to SPIR-V 1.5 using
/// `PhysicalStorageBuffer64`.
pub fn emit_vertex_bda(program: &Program) -> Result<SpirvShader, ShaderError> {
    emit_vertex_bda_with_inputs(program, &[])
}

/// Emits a GFX10 vertex [`Program`] with `StageIo::Vs` vertex attribute inputs
/// mapped to Vulkan `Location` inputs.
pub fn emit_vertex_bda_with_inputs(
    program: &Program,
    vs_inputs: &[crate::native::VsInput],
) -> Result<SpirvShader, ShaderError> {
    emit_stage_bda_with_vs(program, SpirvStage::Vertex, vs_inputs)
}

/// Emits a GFX10 pixel/fragment [`Program`] directly to SPIR-V 1.5 using
/// `PhysicalStorageBuffer64`.
pub fn emit_pixel_bda(program: &Program) -> Result<SpirvShader, ShaderError> {
    emit_stage_bda(program, SpirvStage::Pixel)
}

/// Emits a GFX10 mesh [`Program`] directly to SPIR-V 1.5 (`MeshEXT`) using
/// `SPV_EXT_mesh_shader` and `PhysicalStorageBuffer64`.
pub fn emit_mesh_bda(
    program: &Program,
    local_size: [u32; 3],
    max_vertices: u32,
    max_primitives: u32,
) -> Result<SpirvShader, ShaderError> {
    emit_stage_bda(
        program,
        SpirvStage::Mesh {
            local_size,
            max_vertices: max_vertices.max(1),
            max_primitives: max_primitives.max(1),
        },
    )
}

fn structurize_selection_tails(input: &Program) -> Program {
    let mut prog = input.clone();
    let mut next_val = prog
        .inputs
        .iter()
        .map(|&(_, v)| v.0)
        .chain(prog.blocks.iter().flat_map(|b| {
            b.phis
                .iter()
                .map(|p| p.value.0)
                .chain(b.insts.iter().flat_map(|i| i.writes.iter().map(|w| w.1.0)))
        }))
        .max()
        .unwrap_or(0)
        + 1;

    // Normalize loop headers so each loop header has at most one back-edge block
    // (and never a self-loop back-edge `h -> h`).
    {
        let (rpo, rpo_pos) = compute_rpo(&prog);
        for &h in &rpo {
            let back_preds: Vec<usize> = prog.blocks[h]
                .preds
                .iter()
                .copied()
                .filter(|&p| rpo_pos[p] != usize::MAX && rpo_pos[p] >= rpo_pos[h])
                .collect();
            let needs_latch = back_preds.len() > 1
                || (back_preds.len() == 1
                    && (back_preds[0] == h
                        || matches!(prog.blocks[back_preds[0]].exit, Exit::Branch { .. })));
            if needs_latch {
                let latch_idx = prog.blocks.len();
                let mut latch_phis = Vec::new();
                let back_set: HashSet<usize> = back_preds.iter().copied().collect();
                let mut kept_preds = Vec::new();
                let mut back_pos = Vec::new();
                for (idx, &p) in prog.blocks[h].preds.iter().enumerate() {
                    if back_set.contains(&p) {
                        back_pos.push(idx);
                    } else {
                        kept_preds.push(p);
                    }
                }
                kept_preds.push(latch_idx);
                prog.blocks[h].preds = kept_preds;
                for phi in &mut prog.blocks[h].phis {
                    let lv = crate::ir::Value(next_val);
                    next_val += 1;
                    let mut latch_args = Vec::with_capacity(back_pos.len());
                    for &bp in &back_pos {
                        if let Some(&a) = phi.args.get(bp) {
                            latch_args.push(a);
                        }
                    }
                    latch_phis.push(crate::ir::Phi {
                        reg: phi.reg,
                        value: lv,
                        args: latch_args,
                    });
                    let mut new_args: Vec<_> = phi
                        .args
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| !back_pos.contains(i))
                        .map(|(_, &a)| a)
                        .collect();
                    new_args.push(lv);
                    phi.args = new_args;
                }
                let latch_preds: Vec<usize> = back_pos.iter().map(|_| 0).collect();
                let mut lp = Vec::with_capacity(latch_preds.len());
                for &p in &back_preds {
                    if !lp.contains(&p) {
                        lp.push(p);
                    }
                }
                for &p in &lp {
                    match &mut prog.blocks[p].exit {
                        Exit::Jump(tgt) if *tgt == h => *tgt = latch_idx,
                        Exit::Branch { taken, not_taken } => {
                            if *taken == h {
                                *taken = latch_idx;
                            }
                            if *not_taken == h {
                                *not_taken = latch_idx;
                            }
                        }
                        _ => {}
                    }
                }
                prog.blocks.push(crate::ir::Block {
                    offset: prog.blocks[h].offset,
                    preds: lp,
                    phis: latch_phis,
                    insts: Vec::new(),
                    store_waits: Vec::new(),
                    exit: Exit::Jump(h),
                });
            }
        }
    }

    for _ in 0..512 {
        let (rpo, rpo_pos) = compute_rpo(&prog);
        let merges = analyze_cfg_merges(&prog, &rpo, &rpo_pos);
        // Precompute per-block whether any value defined in block `b` is read
        // by an instruction in a different block, avoiding an O(B^3) scan per candidate.
        let used_outside: Vec<bool> = {
            let mut def_block: HashMap<crate::ir::Value, usize> = HashMap::new();
            for (bi, blk) in prog.blocks.iter().enumerate() {
                for phi in &blk.phis {
                    def_block.insert(phi.value, bi);
                }
                for inst in &blk.insts {
                    for &(_, v) in &inst.writes {
                        def_block.insert(v, bi);
                    }
                }
            }
            let mut flags = vec![false; prog.blocks.len()];
            for (bi, blk) in prog.blocks.iter().enumerate() {
                for inst in &blk.insts {
                    for &(_, v) in &inst.reads {
                        if let Some(&db) = def_block.get(&v)
                            && db != bi
                        {
                            flags[db] = true;
                        }
                    }
                }
            }
            flags
        };
        let mut edit: Option<(usize, usize)> = None;
        'outer: for &h in &rpo {
            if merges.loops.contains_key(&h) || !matches!(prog.blocks[h].exit, Exit::Branch { .. }) {
                continue;
            }
            let merge = merges.selections.get(&h).copied().unwrap_or(usize::MAX);
            let merge_pos = if merge < prog.blocks.len() { rpo_pos[merge] } else { usize::MAX };
            for &x in &rpo {
                if rpo_pos[x] < rpo_pos[h] || rpo_pos[x] >= merge_pos {
                    continue;
                }
                if !dominates(&merges.idom, &rpo_pos, h, x) {
                    continue;
                }
                for succ in prog.blocks[x].exit.successors() {
                    if prog.blocks[succ].preds.len() <= 1
                        || succ == merge
                        || rpo_pos[succ] <= rpo_pos[x]
                        || rpo_pos[succ] >= merge_pos
                        || dominates(&merges.idom, &rpo_pos, h, succ)
                        || merges.loops.contains_key(&succ)
                    {
                        continue;
                    }
                    let ok_tail = match prog.blocks[succ].exit {
                        Exit::Jump(ts) => rpo_pos[ts] > rpo_pos[succ],
                        Exit::End | Exit::Indirect => true,
                        Exit::Branch { taken, not_taken } => {
                            prog.blocks.len() < 2048
                                && prog.blocks[succ].insts.len() <= 64
                                && rpo_pos[taken] > rpo_pos[succ]
                                && rpo_pos[not_taken] > rpo_pos[succ]
                                && !used_outside[succ]
                        }
                    };
                    if ok_tail {
                        edit = Some((x, succ));
                        break 'outer;
                    }
                }
            }
        }
        let Some((x, t)) = edit else {
            break;
        };

        let mut t_clone = prog.blocks[t].clone();
        let pos_in_t = prog.blocks[t].preds.iter().position(|&p| p == x);
        if let Some(pos) = pos_in_t {
            prog.blocks[t].preds.remove(pos);
            t_clone.preds = vec![x];
            for (pi, phi) in prog.blocks[t].phis.iter_mut().enumerate() {
                let arg = phi.args.remove(pos);
                t_clone.phis[pi].args = vec![arg];
            }
        } else {
            t_clone.preds = vec![x];
            for phi in &mut t_clone.phis {
                phi.args.truncate(1);
            }
        }

        let mut remap: HashMap<crate::ir::Value, crate::ir::Value> = HashMap::new();
        for phi in &mut t_clone.phis {
            let nv = crate::ir::Value(next_val);
            next_val += 1;
            remap.insert(phi.value, nv);
            phi.value = nv;
        }
        for inst in &mut t_clone.insts {
            for (_, v) in &mut inst.reads {
                if let Some(&nv) = remap.get(v) {
                    *v = nv;
                }
            }
            for (_, v) in &mut inst.writes {
                let nv = crate::ir::Value(next_val);
                next_val += 1;
                remap.insert(*v, nv);
                *v = nv;
            }
        }

        let new_idx = prog.blocks.len();
        let mut seen_succs = Vec::new();
        for ts in t_clone.exit.successors() {
            if seen_succs.contains(&ts) {
                continue;
            }
            seen_succs.push(ts);
            let tpos = prog.blocks[ts].preds.iter().position(|&p| p == t);
            prog.blocks[ts].preds.push(new_idx);
            if let Some(tp) = tpos {
                for phi in &mut prog.blocks[ts].phis {
                    if let Some(&a) = phi.args.get(tp) {
                        phi.args.push(remap.get(&a).copied().unwrap_or(a));
                    }
                }
            }
        }
        prog.blocks.push(t_clone);
        match &mut prog.blocks[x].exit {
            Exit::Jump(tgt) if *tgt == t => *tgt = new_idx,
            Exit::Branch { taken, not_taken } => {
                if *taken == t {
                    *taken = new_idx;
                }
                if *not_taken == t {
                    *not_taken = new_idx;
                }
            }
            _ => {}
        }
    }
    prog
}

fn emit_stage_bda(program: &Program, stage: SpirvStage) -> Result<SpirvShader, ShaderError> {
    emit_stage_bda_with_vs(program, stage, &[])
}

fn emit_stage_bda_with_vs(
    program: &Program,
    stage: SpirvStage,
    vs_inputs: &[crate::native::VsInput],
) -> Result<SpirvShader, ShaderError> {
    emit_checked(program, stage, vs_inputs, true)
}

/// Emits `program` for `stage`, with the in-process structured-CFG check.
pub fn emit_checked_stage(
    program: &Program,
    stage: SpirvStage,
    vs_inputs: &[crate::native::VsInput],
) -> Result<SpirvShader, ShaderError> {
    emit_checked(program, stage, vs_inputs, true)
}

/// Emits `program` for `stage` without the in-process structured-CFG check:
/// for tools that hand the module to `spirv-val` to name what is wrong
/// (`cargo xtask spirv-val`). Drivers must never get a module from this.
pub fn emit_unchecked(
    program: &Program,
    stage: SpirvStage,
    vs_inputs: &[crate::native::VsInput],
) -> Result<SpirvShader, ShaderError> {
    emit_checked(program, stage, vs_inputs, false)
}

fn emit_checked(
    program: &Program,
    stage: SpirvStage,
    vs_inputs: &[crate::native::VsInput],
    check_cfg: bool,
) -> Result<SpirvShader, ShaderError> {
    if program.blocks.is_empty() {
        return Err(ShaderError::Unsupported { offset: 0, what: "empty program" });
    }
    let structurized = structurize_selection_tails(program);
    let program = &structurized;
    let (user_data_base, user_data_dwords, bda_base_slot, push_dwords): (u32, u32, u32, u32) = match stage {
        SpirvStage::Vertex => (0, 15, 30, 34),
        SpirvStage::Pixel => (15, 15, 30, 34),
        SpirvStage::Compute { .. } | SpirvStage::Mesh { .. } => (0, 16, 16, 20),
    };
    // Push-constant slot holding the upper 32 bits of the title descriptor-heap
    // base, so a 32-bit Root::Table pointer reconstructs its full 64-bit VA.
    let table_hi_slot: u32 = bda_base_slot + 2;
    const LDS_DWORDS: u32 = 16384; // 64 KiB workgroup LDS

    let local_size = match stage {
        SpirvStage::Compute { local_size } | SpirvStage::Mesh { local_size, .. } => local_size,
        SpirvStage::Vertex | SpirvStage::Pixel => [1, 1, 1],
    };
    let uses_lds = matches!(stage, SpirvStage::Compute { .. } | SpirvStage::Mesh { .. })
        && program
            .blocks
            .iter()
            .any(|blk| blk.insts.iter().any(|i| matches!(i.fields, Fields::Ds { .. })));
    let uses_images = program
        .blocks
        .iter()
        .any(|blk| blk.insts.iter().any(|i| matches!(i.fields, Fields::Image { .. })));

    let mut b = SpirvBuilder::new();
    let t_void = b.t_void();
    let t_bool = b.t_bool();
    let t_u32 = b.t_u32();
    let t_i32 = b.t_i32();
    let t_u64 = b.t_u64();
    let t_f32 = b.t_f32();
    let t_v3u32 = b.t_v3u32();
    let t_v2f32 = b.alloc_id();
    push_inst(&mut b.types_consts, OP_TYPE_VECTOR, &[t_v2f32, t_f32, 2]);
    let t_ptr_bda_u32 = b.t_ptr_bda_u32();
    let t_struct_u32x2 = b.alloc_id();
    push_inst(&mut b.types_consts, OP_TYPE_STRUCT, &[t_struct_u32x2, t_u32, t_u32]);
    let t_struct_i32x2 = b.alloc_id();
    push_inst(&mut b.types_consts, OP_TYPE_STRUCT, &[t_struct_i32x2, t_i32, t_i32]);
    let glsl_ext = b.glsl_ext.unwrap();

    // Push constant struct { uint data[push_dwords]; }
    let c_push_len = b.c_u32(push_dwords);
    let t_push_arr = b.alloc_id();
    push_inst(&mut b.types_consts, OP_TYPE_ARRAY, &[t_push_arr, t_u32, c_push_len]);
    push_inst(&mut b.decorations, OP_DECORATE, &[t_push_arr, DEC_ARRAY_STRIDE, 4]);
    let t_push_struct = b.alloc_id();
    push_inst(&mut b.types_consts, OP_TYPE_STRUCT, &[t_push_struct, t_push_arr]);
    push_inst(&mut b.decorations, OP_DECORATE, &[t_push_struct, DEC_BLOCK]);
    push_inst(&mut b.decorations, OP_MEMBER_DECORATE, &[t_push_struct, 0, DEC_OFFSET, 0]);
    let t_ptr_push_struct = b.alloc_id();
    push_inst(&mut b.types_consts, OP_TYPE_POINTER, &[t_ptr_push_struct, SC_PUSH_CONSTANT, t_push_struct]);
    let t_ptr_push_u32 = b.alloc_id();
    push_inst(&mut b.types_consts, OP_TYPE_POINTER, &[t_ptr_push_u32, SC_PUSH_CONSTANT, t_u32]);
    let v_push = b.alloc_id();
    push_inst(&mut b.globals, OP_VARIABLE, &[t_ptr_push_struct, v_push, SC_PUSH_CONSTANT]);

    // Optional Workgroup LDS array: `shared uint lds[16384];`
    let lds_info = if uses_lds {
        let c_lds_len = b.c_u32(LDS_DWORDS);
        let t_lds_arr = b.alloc_id();
        push_inst(&mut b.types_consts, OP_TYPE_ARRAY, &[t_lds_arr, t_u32, c_lds_len]);
        let t_ptr_lds_arr = b.alloc_id();
        push_inst(&mut b.types_consts, OP_TYPE_POINTER, &[t_ptr_lds_arr, SC_WORKGROUP, t_lds_arr]);
        let t_ptr_lds_u32 = b.alloc_id();
        push_inst(&mut b.types_consts, OP_TYPE_POINTER, &[t_ptr_lds_u32, SC_WORKGROUP, t_u32]);
        let v_lds = b.alloc_id();
        push_inst(&mut b.globals, OP_VARIABLE, &[t_ptr_lds_arr, v_lds, SC_WORKGROUP]);
        Some((v_lds, t_ptr_lds_u32))
    } else {
        None
    };

    // Built-in inputs & stage I/O variables.
    let t_ptr_in_v3 = b.alloc_id();
    push_inst(&mut b.types_consts, OP_TYPE_POINTER, &[t_ptr_in_v3, SC_INPUT, t_v3u32]);
    let t_ptr_in_u32 = b.alloc_id();
    push_inst(&mut b.types_consts, OP_TYPE_POINTER, &[t_ptr_in_u32, SC_INPUT, t_u32]);
    let t_v4f32 = b.alloc_id();
    push_inst(&mut b.types_consts, OP_TYPE_VECTOR, &[t_v4f32, t_f32, 4]);
    let t_v2i32 = b.alloc_id();
    push_inst(&mut b.types_consts, OP_TYPE_VECTOR, &[t_v2i32, t_i32, 2]);
    // Collect the distinct texture (`rsrc`) and sampler (`sampler`) SSA Values
    // across all `Fields::Image` instructions, so each gets its own descriptor
    // binding. Slots are assigned in ascending `rsrc`/`sampler` SGPR-code order
    // — the same ascending root-table descriptor order `draw.rs` binds — so the
    // two agree on which texture lands in which binding. Must match
    // `vk::GRAPHICS_MAX_SAMPLED_IMAGES` (16).
    const GRAPHICS_MAX_SAMPLED_IMAGES: usize = 16;
    let mut tex_pairs: Vec<(u8, Value)> = Vec::new();
    let mut samp_pairs: Vec<(u8, Value)> = Vec::new();
    // Map each SSA Value written by an Smem load to its origin
    // (base SGPR code, byte offset), so texture bindings can be ordered by
    // (base_sgpr, table_offset) to match draw.rs's root-table binding order.
    let mut smem_origin: HashMap<Value, (u8, i32)> = HashMap::new();
    if uses_images {
        for blk in &program.blocks {
            for inst in &blk.insts {
                if let Fields::Smem { base, offset, .. } = &inst.fields
                    && let Operand::Scalar { code, .. } = base
                {
                    for w in &inst.writes {
                        smem_origin.insert(w.1, (*code, *offset));
                    }
                }
            }
        }
        for blk in &program.blocks {
            for inst in &blk.insts {
                if let Fields::Image { rsrc, sampler, .. } = &inst.fields {
                    if let Operand::Scalar { code, .. } = rsrc
                        && let Some(v) = inst.read(Reg::S(*code))
                        && !tex_pairs.iter().any(|&(_, t)| t == v)
                        && tex_pairs.len() < GRAPHICS_MAX_SAMPLED_IMAGES
                    {
                        tex_pairs.push((*code, v));
                    }
                    if let Some(Operand::Scalar { code, .. }) = sampler
                        && let Some(v) = inst.read(Reg::S(*code))
                        && !samp_pairs.iter().any(|&(_, t)| t == v)
                        && samp_pairs.len() < GRAPHICS_MAX_SAMPLED_IMAGES
                    {
                        samp_pairs.push((*code, v));
                    }
                }
            }
        }
        tex_pairs.sort_by_key(|&(code, v)| {
            (smem_origin.get(&v).copied().unwrap_or((u8::MAX, i32::MAX)), code)
        });
        samp_pairs.sort_by_key(|&(code, _)| code);
    }
    let tex_values: Vec<Value> = tex_pairs.iter().map(|&(_, v)| v).collect();
    let samp_values: Vec<Value> = samp_pairs.iter().map(|&(_, v)| v).collect();
    let img_info = if uses_images {
        let t_img2d = b.alloc_id();
        push_inst(&mut b.types_consts, OP_TYPE_IMAGE, &[t_img2d, t_f32, 1, 0, 0, 0, 1, 0]);
        let t_sampler = b.alloc_id();
        push_inst(&mut b.types_consts, OP_TYPE_SAMPLER, &[t_sampler]);
        let t_sampled_img = b.alloc_id();
        push_inst(&mut b.types_consts, OP_TYPE_SAMPLED_IMAGE, &[t_sampled_img, t_img2d]);
        let t_storage_img = b.alloc_id();
        push_inst(&mut b.types_consts, OP_TYPE_IMAGE, &[t_storage_img, t_f32, 1, 0, 0, 0, 2, 1]);

        let t_ptr_img = b.alloc_id();
        push_inst(&mut b.types_consts, OP_TYPE_POINTER, &[t_ptr_img, SC_UNIFORM_CONSTANT, t_img2d]);
        let t_ptr_samp = b.alloc_id();
        push_inst(&mut b.types_consts, OP_TYPE_POINTER, &[t_ptr_samp, SC_UNIFORM_CONSTANT, t_sampler]);
        let t_ptr_simg = b.alloc_id();
        push_inst(&mut b.types_consts, OP_TYPE_POINTER, &[t_ptr_simg, SC_UNIFORM_CONSTANT, t_storage_img]);

        // One texture variable per distinct `rsrc` Value, at binding = slot.
        let mut v_tex: Vec<u32> = Vec::with_capacity(tex_values.len());
        for slot in 0..tex_values.len() {
            let v = b.alloc_id();
            push_inst(&mut b.globals, OP_VARIABLE, &[t_ptr_img, v, SC_UNIFORM_CONSTANT]);
            push_inst(&mut b.decorations, OP_DECORATE, &[v, DEC_DESCRIPTOR_SET, 0]);
            push_inst(&mut b.decorations, OP_DECORATE, &[v, DEC_BINDING, slot as u32]);
            v_tex.push(v);
        }
        // One sampler variable per distinct `sampler` Value, at binding 16+slot.
        let mut v_samp: Vec<u32> = Vec::with_capacity(samp_values.len());
        for slot in 0..samp_values.len() {
            let v = b.alloc_id();
            push_inst(&mut b.globals, OP_VARIABLE, &[t_ptr_samp, v, SC_UNIFORM_CONSTANT]);
            push_inst(&mut b.decorations, OP_DECORATE, &[v, DEC_DESCRIPTOR_SET, 0]);
            push_inst(&mut b.decorations, OP_DECORATE, &[v, DEC_BINDING, 16 + slot as u32]);
            v_samp.push(v);
        }
        // Storage image at 2N (32).
        let v_uav_img = b.alloc_id();
        push_inst(&mut b.globals, OP_VARIABLE, &[t_ptr_simg, v_uav_img, SC_UNIFORM_CONSTANT]);
        push_inst(&mut b.decorations, OP_DECORATE, &[v_uav_img, DEC_DESCRIPTOR_SET, 0]);
        push_inst(&mut b.decorations, OP_DECORATE, &[v_uav_img, DEC_BINDING, 32]);

        Some((t_img2d, t_sampler, t_sampled_img, t_storage_img, v_tex, v_samp, v_uav_img, tex_values, samp_values))
    } else {
        None
    };
    let t_ptr_in_v4f = b.alloc_id();
    push_inst(&mut b.types_consts, OP_TYPE_POINTER, &[t_ptr_in_v4f, SC_INPUT, t_v4f32]);
    let t_ptr_out_v4f = b.alloc_id();
    push_inst(&mut b.types_consts, OP_TYPE_POINTER, &[t_ptr_out_v4f, SC_OUTPUT, t_v4f32]);

    let v_lane_var = b.alloc_id();
    push_inst(&mut b.globals, OP_VARIABLE, &[t_ptr_in_u32, v_lane_var, SC_INPUT]);
    push_inst(&mut b.decorations, OP_DECORATE, &[v_lane_var, DEC_BUILTIN, BUILTIN_SUBGROUP_LOCAL_INVOCATION_ID]);
    if stage == SpirvStage::Pixel {
        push_inst(&mut b.decorations, OP_DECORATE, &[v_lane_var, DEC_FLAT]);
    }

    let mut v_lid = 0u32;
    let mut v_wgid = 0u32;
    let mut v_vtx_idx = 0u32;
    let mut v_inst_idx = 0u32;
    let mut v_frag_coord = 0u32;
    let mut vs_in_vars: Vec<(u8, u8, u8, u32)> = Vec::new();
    let mut exp_vars: HashMap<u8, u32> = HashMap::new();
    let mut attr_vars: HashMap<u8, u32> = HashMap::new();

    // Main function signature.
    let t_fn = b.alloc_id();
    push_inst(&mut b.types_consts, OP_TYPE_FUNCTION, &[t_fn, t_void]);
    let fn_main = b.alloc_id();

    let exec_model = match stage {
        SpirvStage::Compute { .. } => EXEC_GLCOMPUTE,
        SpirvStage::Vertex => EXEC_VERTEX,
        SpirvStage::Pixel => EXEC_FRAGMENT,
        SpirvStage::Mesh { .. } => EXEC_MESH_EXT,
    };
    let mut ep_ops = vec![exec_model, fn_main];
    ep_ops.extend(encode_string("main"));
    ep_ops.push(v_push);
    ep_ops.push(v_lane_var);
    if let Some((_, _, _, _, v_tex, v_samp, v_uav_img, _, _)) = &img_info {
        for &v in v_tex {
            ep_ops.push(v);
        }
        for &v in v_samp {
            ep_ops.push(v);
        }
        ep_ops.push(*v_uav_img);
    }

    match stage {
        SpirvStage::Compute { .. } | SpirvStage::Mesh { .. } => {
            if let SpirvStage::Mesh { max_vertices, max_primitives, .. } = stage {
                push_inst(&mut b.capabilities, OP_CAPABILITY, &[CAP_MESH_SHADING_EXT]);
                let ext = encode_string("SPV_EXT_mesh_shader");
                push_inst(&mut b.extensions, OP_EXTENSION, &ext);
                push_inst(&mut b.exec_modes, OP_EXECUTION_MODE, &[fn_main, MODE_OUTPUT_VERTICES, max_vertices]);
                push_inst(&mut b.exec_modes, OP_EXECUTION_MODE, &[fn_main, MODE_OUTPUT_PRIMITIVES_EXT, max_primitives]);
                push_inst(&mut b.exec_modes, OP_EXECUTION_MODE, &[fn_main, MODE_OUTPUT_TRIANGLES_EXT]);
            }
            v_lid = b.alloc_id();
            push_inst(&mut b.globals, OP_VARIABLE, &[t_ptr_in_v3, v_lid, SC_INPUT]);
            push_inst(&mut b.decorations, OP_DECORATE, &[v_lid, DEC_BUILTIN, BUILTIN_LOCAL_INVOCATION_ID]);
            v_wgid = b.alloc_id();
            push_inst(&mut b.globals, OP_VARIABLE, &[t_ptr_in_v3, v_wgid, SC_INPUT]);
            push_inst(&mut b.decorations, OP_DECORATE, &[v_wgid, DEC_BUILTIN, BUILTIN_WORKGROUP_ID]);
            ep_ops.push(v_lid);
            ep_ops.push(v_wgid);
            if let Some((v_lds, _)) = lds_info {
                ep_ops.push(v_lds);
            }
            push_inst(&mut b.exec_modes, OP_EXECUTION_MODE, &[fn_main, MODE_LOCAL_SIZE, local_size[0], local_size[1], local_size[2]]);
        }
        SpirvStage::Vertex => {
            v_vtx_idx = b.alloc_id();
            push_inst(&mut b.globals, OP_VARIABLE, &[t_ptr_in_u32, v_vtx_idx, SC_INPUT]);
            push_inst(&mut b.decorations, OP_DECORATE, &[v_vtx_idx, DEC_BUILTIN, BUILTIN_VERTEX_INDEX]);
            v_inst_idx = b.alloc_id();
            push_inst(&mut b.globals, OP_VARIABLE, &[t_ptr_in_u32, v_inst_idx, SC_INPUT]);
            push_inst(&mut b.decorations, OP_DECORATE, &[v_inst_idx, DEC_BUILTIN, BUILTIN_INSTANCE_INDEX]);
            ep_ops.push(v_vtx_idx);
            ep_ops.push(v_inst_idx);
            let mut seen_rows: HashMap<u8, u32> = HashMap::new();
            for inp in vs_inputs {
                let var = *seen_rows.entry(inp.row).or_insert_with(|| {
                    let v = b.alloc_id();
                    push_inst(&mut b.globals, OP_VARIABLE, &[t_ptr_in_v4f, v, SC_INPUT]);
                    push_inst(&mut b.decorations, OP_DECORATE, &[v, DEC_LOCATION, u32::from(inp.row)]);
                    ep_ops.push(v);
                    v
                });
                vs_in_vars.push((inp.row, inp.mask, inp.vgpr, var));
            }
        }
        SpirvStage::Pixel => {
            v_frag_coord = b.alloc_id();
            push_inst(&mut b.globals, OP_VARIABLE, &[t_ptr_in_v4f, v_frag_coord, SC_INPUT]);
            push_inst(&mut b.decorations, OP_DECORATE, &[v_frag_coord, DEC_BUILTIN, BUILTIN_FRAG_COORD]);
            ep_ops.push(v_frag_coord);
            push_inst(&mut b.exec_modes, OP_EXECUTION_MODE, &[fn_main, MODE_ORIGIN_UPPER_LEFT]);
        }
    }
    if matches!(stage, SpirvStage::Vertex | SpirvStage::Pixel) {
        for blk in &program.blocks {
            for inst in &blk.insts {
                if let Fields::Exp { target, .. } = inst.fields {
                    // GFX10 pixel export targets: 0..=7 colour, 8 MRTZ, 9 null.
                    // Only colour targets map to Vulkan outputs; the others
                    // are dropped (a `Location 9` output crashes RADV).
                    if matches!(stage, SpirvStage::Pixel) && target >= 8 {
                        continue;
                    }
                    exp_vars.entry(target).or_insert_with(|| {
                        let var = b.alloc_id();
                        push_inst(&mut b.globals, OP_VARIABLE, &[t_ptr_out_v4f, var, SC_OUTPUT]);
                        if target == 12 {
                            push_inst(&mut b.decorations, OP_DECORATE, &[var, DEC_BUILTIN, BUILTIN_POSITION]);
                        } else if target >= 32 {
                            push_inst(&mut b.decorations, OP_DECORATE, &[var, DEC_LOCATION, u32::from(target - 32)]);
                        } else {
                            push_inst(&mut b.decorations, OP_DECORATE, &[var, DEC_LOCATION, u32::from(target)]);
                        }
                        ep_ops.push(var);
                        var
                    });
                } else if let Fields::Vintrp { attr: Operand::Attr { index, .. }, .. } = inst.fields {
                    attr_vars.entry(index).or_insert_with(|| {
                        let var = b.alloc_id();
                        push_inst(&mut b.globals, OP_VARIABLE, &[t_ptr_in_v4f, var, SC_INPUT]);
                        push_inst(&mut b.decorations, OP_DECORATE, &[var, DEC_LOCATION, u32::from(index)]);
                        ep_ops.push(var);
                        var
                    });
                }
            }
        }
    }
    push_inst(&mut b.entry_points, OP_ENTRY_POINT, &ep_ops);

    // Pre-allocate SPIR-V labels: an entry prelude label + one per IR block.
    // Using a dedicated prelude label ensures block 0 can be a loop header
    // with incoming edges (SPIR-V forbids branching back to the function's
    // entry block!).
    let prelude_label = b.alloc_id();
    let block_labels: Vec<u32> = (0..program.blocks.len()).map(|_| b.alloc_id()).collect();
    let mut block_exit_labels: Vec<u32> = block_labels.clone();
    let (rpo, rpo_pos) = compute_rpo(program);
    let merges = analyze_cfg_merges(program, &rpo, &rpo_pos);
    let mut claimed_merges: HashSet<usize> = HashSet::new();
    let mut active_trampolines: Vec<(usize, usize, u32)> = Vec::new();
    let mut extra_trampolines: Vec<(u32, usize, u32)> = Vec::new();
    let mut unreachable_merges: Vec<u32> = Vec::new();
    let mut cloned_returns: Vec<u32> = Vec::new();
    let mut redirected_preds: HashMap<(usize, usize), u32> = HashMap::new();
    let mut tramp_preds: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut spv_edges: HashMap<u32, Vec<u32>> = HashMap::new();

    // Pre-allocate Phi result IDs and record whether a value is boolean (SCC or VCC compare).
    let mut vals: HashMap<Value, u32> = HashMap::new();
    let mut bool_vals: HashSet<Value> = HashSet::new();
    for blk in &program.blocks {
        for phi in &blk.phis {
            if matches!(phi.reg, Reg::Scc) {
                bool_vals.insert(phi.value);
            }
            let id = b.alloc_id();
            vals.insert(phi.value, id);
        }
    }

    // Begin function body (entry prelude).
    push_inst(&mut b.functions, OP_FUNCTION, &[t_void, fn_main, 0, t_fn]);
    push_inst(&mut b.functions, OP_LABEL, &[prelude_label]);

    let c_zero = b.c_u32(0);
    let c_one = b.c_u32(1);
    let c_zero_u64 = b.c_u64(0);
    let c_va_limit_u64 = b.c_u64(1u64 << 40);
    let c_scope_dev = b.c_u32(SCOPE_DEVICE);
    let c_scope_wg = b.c_u32(SCOPE_WORKGROUP);
    let c_sem_none = b.c_u32(SEM_NONE);
    let c_sem_wg = b.c_u32(SEM_ACQ_REL_WORKGROUP);

    let (lid_vec, wgid_vec, vtx_id, inst_id, frag_vec) = match stage {
        SpirvStage::Compute { .. } | SpirvStage::Mesh { .. } => {
            let lid = b.alloc_id();
            push_inst(&mut b.functions, OP_LOAD, &[t_v3u32, lid, v_lid]);
            let wg = b.alloc_id();
            push_inst(&mut b.functions, OP_LOAD, &[t_v3u32, wg, v_wgid]);
            (lid, wg, c_zero, c_zero, c_zero)
        }
        SpirvStage::Vertex => {
            let vi = b.alloc_id();
            push_inst(&mut b.functions, OP_LOAD, &[t_u32, vi, v_vtx_idx]);
            let ii = b.alloc_id();
            push_inst(&mut b.functions, OP_LOAD, &[t_u32, ii, v_inst_idx]);
            (c_zero, c_zero, vi, ii, c_zero)
        }
        SpirvStage::Pixel => {
            let fc = b.alloc_id();
            push_inst(&mut b.functions, OP_LOAD, &[t_v4f32, fc, v_frag_coord]);
            (c_zero, c_zero, c_zero, c_zero, fc)
        }
    };

    let load_push_u32 = |b: &mut SpirvBuilder, idx: u32| -> u32 {
        let c_i = b.c_u32(idx);
        let ptr = b.alloc_id();
        push_inst(&mut b.functions, OP_ACCESS_CHAIN, &[t_ptr_push_u32, ptr, v_push, c_zero, c_i]);
        let loaded = b.alloc_id();
        push_inst(&mut b.functions, OP_LOAD, &[t_u32, loaded, ptr]);
        loaded
    };
    let bda_lo = load_push_u32(&mut b, bda_base_slot);
    let bda_hi = load_push_u32(&mut b, bda_base_slot + 1);
    // Upper 32 bits of the title descriptor-heap base VA, used to reconstruct
    // full 64-bit addresses from 32-bit Root::Table pointers.
    let table_hi = load_push_u32(&mut b, table_hi_slot);
    let bda_lo64 = b.alloc_id();
    push_inst(&mut b.functions, OP_U_CONVERT, &[t_u64, bda_lo64, bda_lo]);
    let bda_hi64 = b.alloc_id();
    push_inst(&mut b.functions, OP_U_CONVERT, &[t_u64, bda_hi64, bda_hi]);
    let c32_u64 = b.c_u64(32);
    let bda_hi_sh = b.alloc_id();
    push_inst(&mut b.functions, OP_SHIFT_LEFT_LOGICAL, &[t_u64, bda_hi_sh, bda_hi64, c32_u64]);
    let bda_base_u64 = b.alloc_id();
    push_inst(&mut b.functions, OP_BITWISE_OR, &[t_u64, bda_base_u64, bda_lo64, bda_hi_sh]);
    let has_bda_base = b.alloc_id();
    push_inst(&mut b.functions, OP_I_NOT_EQUAL, &[t_bool, has_bda_base, bda_base_u64, c_zero_u64]);
    // A separate store/atomic sink inside mapped BDA tile 0 (bda_base + 4096),
    // so invalid stores cannot corrupt the load zero page at bda_base + 0.
    let c_sink_off_u64 = b.c_u64(4096);
    let bda_sink_store_u64 = b.alloc_id();
    push_inst(&mut b.functions, OP_I_ADD, &[t_u64, bda_sink_store_u64, bda_base_u64, c_sink_off_u64]);

    let mut vs_attr_vgprs: HashMap<u8, u32> = HashMap::new();
    if stage == SpirvStage::Vertex && !vs_in_vars.is_empty() {
        let mut loaded_rows: HashMap<u8, u32> = HashMap::new();
        for &(row, mask, vgpr, var) in &vs_in_vars {
            let vec_id = *loaded_rows.entry(row).or_insert_with(|| {
                let id = b.alloc_id();
                push_inst(&mut b.functions, OP_LOAD, &[t_v4f32, id, var]);
                id
            });
            for ch in 0..4u8 {
                if (mask >> ch) & 1 != 0 {
                    let comp = b.alloc_id();
                    push_inst(&mut b.functions, OP_COMPOSITE_EXTRACT, &[t_f32, comp, vec_id, u32::from(ch)]);
                    let u = b.alloc_id();
                    push_inst(&mut b.functions, OP_BITCAST, &[t_u32, u, comp]);
                    vs_attr_vgprs.insert(vgpr.saturating_add(ch), u);
                }
            }
        }
    }

    for &(reg, val) in &program.inputs {
        let spv_id = match reg {
            Reg::S(idx) if u32::from(idx) < user_data_dwords => {
                load_push_u32(&mut b, user_data_base + u32::from(idx))
            }
            Reg::S(idx @ 16..=18) if matches!(stage, SpirvStage::Compute { .. } | SpirvStage::Mesh { .. }) => {
                let comp = b.alloc_id();
                push_inst(&mut b.functions, OP_COMPOSITE_EXTRACT, &[t_u32, comp, wgid_vec, u32::from(idx - 16)]);
                comp
            }
            Reg::V(idx @ 0..=2) if matches!(stage, SpirvStage::Compute { .. } | SpirvStage::Mesh { .. }) => {
                let comp = b.alloc_id();
                push_inst(&mut b.functions, OP_COMPOSITE_EXTRACT, &[t_u32, comp, lid_vec, u32::from(idx)]);
                comp
            }
            Reg::V(idx) if stage == SpirvStage::Vertex && vs_attr_vgprs.contains_key(&idx) => {
                vs_attr_vgprs[&idx]
            }
            Reg::V(0) if stage == SpirvStage::Vertex => vtx_id,
            Reg::V(3) if stage == SpirvStage::Vertex => inst_id,
            Reg::V(idx @ 0..=3) if stage == SpirvStage::Pixel => {
                let comp = b.alloc_id();
                push_inst(&mut b.functions, OP_COMPOSITE_EXTRACT, &[t_f32, comp, frag_vec, u32::from(idx)]);
                let bits = b.alloc_id();
                push_inst(&mut b.functions, OP_BITCAST, &[t_u32, bits, comp]);
                bits
            }
            Reg::Scc => {
                bool_vals.insert(val);
                let id = b.alloc_id();
                push_inst(&mut b.functions, OP_I_NOT_EQUAL, &[t_bool, id, c_zero, c_zero]);
                b.bool_as_u32.insert(id, c_zero);
                id
            }
            _ => c_zero,
        };
        vals.insert(val, spv_id);
    }

    // Jump from prelude into block 0.
    push_inst(&mut b.functions, OP_BRANCH, &[block_labels[0]]);

    // Track per-block emitted instructions, then patch Phi operands once all
    // blocks have defined their SSA values!
    struct PhiSlot {
        result_ty: u32,
        result_id: u32,
        reg: Reg,
        preds: Vec<usize>,
        args: Vec<Value>,
    }

    let read_op = |b: &mut SpirvBuilder, vals: &HashMap<Value, u32>, inst: &crate::ir::Inst, op: Operand, dword: u8| -> u32 {
        match op {
            Operand::Scalar { code, .. } => inst
                .read(Reg::S(code.saturating_add(dword)))
                .and_then(|v| vals.get(&v).copied())
                .map(|id| b.bool_as_u32.get(&id).copied().unwrap_or(id))
                .unwrap_or_else(|| b.c_u32(0)),
            Operand::Vector { reg, .. } => inst
                .read(Reg::V(reg.saturating_add(dword)))
                .and_then(|v| vals.get(&v).copied())
                .map(|id| b.bool_as_u32.get(&id).copied().unwrap_or(id))
                .unwrap_or_else(|| b.c_u32(0)),
            Operand::Const(code) => {
                let bits = inline_const(code).unwrap_or(0);
                b.c_u32(bits)
            }
            Operand::Literal(lit) => b.c_u32(lit),
            Operand::Attr { .. } => b.c_u32(0),
        }
    };

    let make_u64 = |b: &mut SpirvBuilder, body: &mut Vec<u32>, lo: u32, hi: u32| -> u32 {
        let lo64 = b.alloc_id();
        push_inst(body, OP_U_CONVERT, &[t_u64, lo64, lo]);
        let hi64 = b.alloc_id();
        push_inst(body, OP_U_CONVERT, &[t_u64, hi64, hi]);
        let c32 = b.c_u64(32);
        let sh = b.alloc_id();
        push_inst(body, OP_SHIFT_LEFT_LOGICAL, &[t_u64, sh, hi64, c32]);
        let res = b.alloc_id();
        push_inst(body, OP_BITWISE_OR, &[t_u64, res, lo64, sh]);
        res
    };

    // Resolves a title address to a BDA physical address, plus a `safe` flag
    // that is false when the address is invalid (0 or >= 2^40, e.g. an
    // uncommitted/"vVIE" descriptor). Invalid addresses must be redirected by
    // the caller to a mapped sink inside BDA tile 0 (loads -> bda_base, stores
    // -> bda_base + 4096) so they read/write defined zeros and never
    // GPUVM-fault the GPU.
    let resolve_bda = |b: &mut SpirvBuilder, body: &mut Vec<u32>, addr: u32| -> (u32, u32) {
        let is_title = b.alloc_id();
        push_inst(body, OP_U_LESS_THAN, &[t_bool, is_title, addr, c_va_limit_u64]);
        let is_nonzero = b.alloc_id();
        push_inst(body, OP_I_NOT_EQUAL, &[t_bool, is_nonzero, addr, c_zero_u64]);
        let use_base_0 = b.alloc_id();
        push_inst(body, OP_LOGICAL_AND, &[t_bool, use_base_0, has_bda_base, is_title]);
        let use_base = b.alloc_id();
        push_inst(body, OP_LOGICAL_AND, &[t_bool, use_base, use_base_0, is_nonzero]);
        let shifted = b.alloc_id();
        push_inst(body, OP_I_ADD, &[t_u64, shifted, bda_base_u64, addr]);
        let out = b.alloc_id();
        push_inst(body, OP_SELECT, &[t_u64, out, use_base, shifted, bda_base_u64]);
        (out, use_base)
    };

    let bda_load_u32 = |b: &mut SpirvBuilder, body: &mut Vec<u32>, addr: u32| -> u32 {
        let (phys, _safe) = resolve_bda(b, body, addr);
        let ptr = b.alloc_id();
        push_inst(body, OP_CONVERT_U_TO_PTR, &[t_ptr_bda_u32, ptr, phys]);
        let out = b.alloc_id();
        push_inst(body, OP_LOAD, &[t_u32, out, ptr, MEM_OP_ALIGNED, 4]);
        out
    };

    let bda_store_u32 = |b: &mut SpirvBuilder, body: &mut Vec<u32>, addr: u32, val: u32| {
        let (phys, safe) = resolve_bda(b, body, addr);
        let store_phys = b.alloc_id();
        push_inst(body, OP_SELECT, &[t_u64, store_phys, safe, phys, bda_sink_store_u64]);
        let ptr = b.alloc_id();
        push_inst(body, OP_CONVERT_U_TO_PTR, &[t_ptr_bda_u32, ptr, store_phys]);
        let _ = val;
        push_inst(body, OP_STORE, &[ptr, val, MEM_OP_ALIGNED, 4]);
    };

    let to_f32 = |b: &mut SpirvBuilder, body: &mut Vec<u32>, u: u32| -> u32 {
        let f = b.alloc_id();
        push_inst(body, OP_BITCAST, &[t_f32, f, u]);
        f
    };
    let to_u32 = |b: &mut SpirvBuilder, body: &mut Vec<u32>, f: u32| -> u32 {
        let u = b.alloc_id();
        push_inst(body, OP_BITCAST, &[t_u32, u, f]);
        u
    };
    let to_i32 = |b: &mut SpirvBuilder, body: &mut Vec<u32>, u: u32| -> u32 {
        let i = b.alloc_id();
        push_inst(body, OP_BITCAST, &[t_i32, i, u]);
        i
    };

    #[allow(clippy::type_complexity)]
    let mut block_bodies: Vec<Option<(u32, Vec<PhiSlot>, Vec<u32>)>> = (0..program.blocks.len()).map(|_| None).collect();

    for &bi in &rpo {
        let blk = &program.blocks[bi];
        let mut phis = Vec::new();
        for phi in &blk.phis {
            let result_ty = if matches!(phi.reg, Reg::Scc) { t_bool } else { t_u32 };
            let result_id = vals[&phi.value];
            phis.push(PhiSlot {
                result_ty,
                result_id,
                reg: phi.reg,
                preds: blk.preds.clone(),
                args: phi.args.clone(),
            });
        }

        let mut body = Vec::new();
        for phi in &phis {
            if phi.result_ty == t_bool {
                let u = b.alloc_id();
                push_inst(&mut body, OP_SELECT, &[t_u32, u, phi.result_id, c_one, c_zero]);
                b.bool_as_u32.insert(phi.result_id, u);
            }
        }
        let mut branch_cond: Option<u32> = None;

        for inst in &blk.insts {
            let name = inst.name();
            match &inst.fields {
                Fields::Sopp { .. } => match name {
                    "s_endpgm" | "s_endpgm_saved" | "s_endpgm_ordered_ps_done" | "s_branch"
                    | "s_nop" | "s_waitcnt" | "s_waitcnt_vscnt" | "s_waitcnt_depctr"
                    | "s_clause" | "s_sendmsg" | "s_sethalt" => {}
                    "s_cbranch_execz" | "s_cbranch_execnz" => {
                        let exec_reg = inst.read(Reg::S(EXEC));
                        let cond = match exec_reg.and_then(|v| vals.get(&v).copied()) {
                            Some(id) if exec_reg.is_some_and(|v| bool_vals.contains(&v)) => {
                                if name == "s_cbranch_execz" {
                                    let inv = b.alloc_id();
                                    push_inst(&mut body, OP_LOGICAL_NOT, &[t_bool, inv, id]);
                                    inv
                                } else {
                                    id
                                }
                            }
                            Some(id) => {
                                let op = if name == "s_cbranch_execz" { OP_I_EQUAL } else { OP_I_NOT_EQUAL };
                                let c = b.alloc_id();
                                push_inst(&mut body, op, &[t_bool, c, id, c_zero]);
                                c
                            }
                            None => {
                                let c = b.alloc_id();
                                if name == "s_cbranch_execz" {
                                    push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, c, c_zero, c_zero]);
                                } else {
                                    push_inst(&mut body, OP_I_EQUAL, &[t_bool, c, c_zero, c_zero]);
                                }
                                c
                            }
                        };
                        branch_cond = Some(cond);
                    }
                    "s_barrier" => {
                        push_inst(&mut body, OP_CONTROL_BARRIER, &[c_scope_wg, c_scope_wg, c_sem_wg]);
                    }
                    "s_cbranch_scc0" | "s_cbranch_scc1" => {
                        let scc_reg = inst.read(Reg::Scc);
                        let scc = match scc_reg.and_then(|v| vals.get(&v).copied()) {
                            Some(id) if scc_reg.is_some_and(|v| bool_vals.contains(&v)) => id,
                            Some(id) => {
                                let c = b.alloc_id();
                                push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, c, id, c_zero]);
                                c
                            }
                            None => {
                                let id = b.alloc_id();
                                push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, id, c_zero, c_zero]);
                                id
                            }
                        };
                        let cond = if name == "s_cbranch_scc0" {
                            let inv = b.alloc_id();
                            push_inst(&mut body, OP_LOGICAL_NOT, &[t_bool, inv, scc]);
                            inv
                        } else {
                            scc
                        };
                        branch_cond = Some(cond);
                    }
                    "s_cbranch_vccz" | "s_cbranch_vccnz" => {
                        let vcc_val = inst.read(Reg::S(VCC));
                        let cond = match vcc_val.and_then(|v| vals.get(&v).copied()) {
                            Some(id) if vcc_val.is_some_and(|v| bool_vals.contains(&v)) => {
                                if name == "s_cbranch_vccz" {
                                    let inv = b.alloc_id();
                                    push_inst(&mut body, OP_LOGICAL_NOT, &[t_bool, inv, id]);
                                    inv
                                } else {
                                    id
                                }
                            }
                            Some(id) => {
                                let op = if name == "s_cbranch_vccz" { OP_I_EQUAL } else { OP_I_NOT_EQUAL };
                                let c = b.alloc_id();
                                push_inst(&mut body, op, &[t_bool, c, id, c_zero]);
                                c
                            }
                            None => {
                                let c = b.alloc_id();
                                push_inst(&mut body, OP_I_EQUAL, &[t_bool, c, c_zero, c_zero]);
                                c
                            }
                        };
                        branch_cond = Some(cond);
                    }
                    _ => {}
                },
                Fields::Sop { dst, src, imm } => {
                    let s0 = src.first().map(|&o| read_op(&mut b, &vals, inst, o, 0)).unwrap_or(c_zero);
                    let s1 = src
                        .get(1)
                        .map(|&o| read_op(&mut b, &vals, inst, o, 0))
                        .unwrap_or_else(|| imm.map(|k| b.c_u32(i32::from(k as i16) as u32)).unwrap_or(c_zero));
                    let res = match name {
                        "s_mov_b32" | "s_movk_i32" => {
                            if let Some(k) = *imm {
                                b.c_u32(i32::from(k as i16) as u32)
                            } else {
                                s0
                            }
                        }
                        "s_add_u32" | "s_add_i32" | "s_addk_i32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_I_ADD, &[t_u32, id, s0, s1]);
                            if let Some(scc) = inst.writes.iter().find(|w| w.0 == Reg::Scc).map(|w| w.1) {
                                let c = b.alloc_id();
                                push_inst(&mut body, OP_U_LESS_THAN, &[t_bool, c, id, s0]);
                                vals.insert(scc, c);
                                bool_vals.insert(scc);
                            }
                            id
                        }
                        "s_addc_u32" => {
                            let sum = b.alloc_id();
                            push_inst(&mut body, OP_I_ADD, &[t_u32, sum, s0, s1]);
                            let carry_b = inst.read(Reg::Scc).and_then(|v| vals.get(&v).copied());
                            if let Some(cb) = carry_b {
                                let carry_u = b.alloc_id();
                                push_inst(&mut body, OP_SELECT, &[t_u32, carry_u, cb, c_one, c_zero]);
                                let id = b.alloc_id();
                                push_inst(&mut body, OP_I_ADD, &[t_u32, id, sum, carry_u]);
                                id
                            } else {
                                sum
                            }
                        }
                        "s_sub_u32" | "s_sub_i32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_I_SUB, &[t_u32, id, s0, s1]);
                            if let Some(scc) = inst.writes.iter().find(|w| w.0 == Reg::Scc).map(|w| w.1) {
                                let c = b.alloc_id();
                                push_inst(&mut body, OP_U_GREATER_THAN, &[t_bool, c, s1, s0]);
                                vals.insert(scc, c);
                                bool_vals.insert(scc);
                            }
                            id
                        }
                        "s_mul_i32" | "s_mulk_i32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_I_MUL, &[t_u32, id, s0, s1]);
                            id
                        }
                        "s_min_u32" | "s_min_i32" | "s_max_u32" | "s_max_i32" => {
                            let op = match name {
                                "s_min_u32" => GLSL_UMIN,
                                "s_min_i32" => GLSL_SMIN,
                                "s_max_u32" => GLSL_UMAX,
                                _ => GLSL_SMAX,
                            };
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_u32, id, glsl_ext, op, s0, s1]);
                            id
                        }
                        "s_lshl_b32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, id, s0, s1]);
                            id
                        }
                        "s_lshr_b32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_RIGHT_LOGICAL, &[t_u32, id, s0, s1]);
                            id
                        }
                        "s_ashr_i32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_RIGHT_ARITHMETIC, &[t_u32, id, s0, s1]);
                            id
                        }
                        "s_wqm_b32" => s0,
                        "s_and_b32" | "s_andn2_b32" | "s_orn2_b32"
                        | "s_and_saveexec_b32" | "s_or_saveexec_b32" | "s_xor_saveexec_b32"
                        | "s_andn2_saveexec_b32" | "s_orn2_saveexec_b32" | "s_andn2_wrexec_b32" => {
                            let rhs = if matches!(name, "s_andn2_b32" | "s_orn2_b32" | "s_andn2_saveexec_b32" | "s_orn2_saveexec_b32" | "s_andn2_wrexec_b32") {
                                let n = b.alloc_id();
                                push_inst(&mut body, OP_NOT, &[t_u32, n, s1]);
                                n
                            } else {
                                s1
                            };
                            let op = match name {
                                "s_orn2_b32" | "s_or_saveexec_b32" | "s_orn2_saveexec_b32" => OP_BITWISE_OR,
                                "s_xor_saveexec_b32" => OP_BITWISE_XOR,
                                _ => OP_BITWISE_AND,
                            };
                            let id = b.alloc_id();
                            push_inst(&mut body, op, &[t_u32, id, s0, rhs]);
                            if let Some(scc) = inst.writes.iter().find(|w| w.0 == Reg::Scc).map(|w| w.1) {
                                let c = b.alloc_id();
                                push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, c, id, c_zero]);
                                vals.insert(scc, c);
                                bool_vals.insert(scc);
                            }
                            id
                        }
                        "s_bitcmp0_b32" | "s_bitcmp1_b32" => {
                            let c31 = b.c_u32(31);
                            let sh_amt = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, sh_amt, s1, c31]);
                            let shifted = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_RIGHT_LOGICAL, &[t_u32, shifted, s0, sh_amt]);
                            let bit = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, bit, shifted, c_one]);
                            let op = if name == "s_bitcmp0_b32" { OP_I_EQUAL } else { OP_I_NOT_EQUAL };
                            let cid = b.alloc_id();
                            push_inst(&mut body, op, &[t_bool, cid, bit, c_zero]);
                            if let Some(scc) = inst.writes.iter().find(|w| w.0 == Reg::Scc).map(|w| w.1) {
                                vals.insert(scc, cid);
                                bool_vals.insert(scc);
                            }
                            continue;
                        }
                        "s_or_b32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_OR, &[t_u32, id, s0, s1]);
                            id
                        }
                        "s_xor_b32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_XOR, &[t_u32, id, s0, s1]);
                            id
                        }
                        "s_not_b32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_NOT, &[t_u32, id, s0]);
                            id
                        }
                        "s_bfe_u32" => {
                            let c31 = b.c_u32(31);
                            let c16 = b.c_u32(16);
                            let c127 = b.c_u32(0x7f);
                            let off = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, off, s1, c31]);
                            let wsh = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_RIGHT_LOGICAL, &[t_u32, wsh, s1, c16]);
                            let cnt = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, cnt, wsh, c127]);
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_BIT_FIELD_U_EXTRACT, &[t_u32, id, s0, off, cnt]);
                            id
                        }
                        "s_cmp_eq_u32" | "s_cmp_eq_i32" | "s_cmpk_eq_u32" | "s_cmpk_eq_i32"
                        | "s_cmp_lg_u32" | "s_cmp_lg_i32" | "s_cmpk_lg_u32" | "s_cmpk_lg_i32"
                        | "s_cmp_lt_u32" | "s_cmp_gt_u32" | "s_cmp_le_u32" | "s_cmp_ge_u32"
                        | "s_cmp_lt_i32" | "s_cmp_gt_i32" | "s_cmp_le_i32" | "s_cmp_ge_i32"
                        | "s_cmpk_lt_u32" | "s_cmpk_gt_u32" | "s_cmpk_le_u32" | "s_cmpk_ge_u32"
                        | "s_cmpk_lt_i32" | "s_cmpk_gt_i32" | "s_cmpk_le_i32" | "s_cmpk_ge_i32" => {
                            let signed = name.ends_with("_i32");
                            let (a, c) = if signed {
                                (to_i32(&mut b, &mut body, s0), to_i32(&mut b, &mut body, s1))
                            } else {
                                (s0, s1)
                            };
                            let op = if name.contains("_eq_") {
                                OP_I_EQUAL
                            } else if name.contains("_lg_") {
                                OP_I_NOT_EQUAL
                            } else if name.contains("_lt_") {
                                if signed { OP_S_LESS_THAN } else { OP_U_LESS_THAN }
                            } else if name.contains("_gt_") {
                                if signed { OP_S_GREATER_THAN } else { OP_U_GREATER_THAN }
                            } else if name.contains("_le_") {
                                if signed { OP_S_LESS_THAN_EQUAL } else { OP_U_LESS_THAN_EQUAL }
                            } else if signed {
                                OP_S_GREATER_THAN_EQUAL
                            } else {
                                OP_U_GREATER_THAN_EQUAL
                            };
                            let id = b.alloc_id();
                            push_inst(&mut body, op, &[t_bool, id, a, c]);
                            if let Some(scc) = inst.writes.iter().find(|w| w.0 == Reg::Scc).map(|w| w.1) {
                                vals.insert(scc, id);
                                bool_vals.insert(scc);
                            }
                            continue;
                        }
                        "s_cselect_b32" => {
                            let scc_reg = inst.read(Reg::Scc);
                            let cond = match scc_reg.and_then(|v| vals.get(&v).copied()) {
                                Some(id) if scc_reg.is_some_and(|v| bool_vals.contains(&v)) => id,
                                Some(id) => {
                                    let c = b.alloc_id();
                                    push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, c, id, c_zero]);
                                    c
                                }
                                None => {
                                    let c = b.alloc_id();
                                    push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, c, c_zero, c_zero]);
                                    c
                                }
                            };
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_SELECT, &[t_u32, id, cond, s0, s1]);
                            id
                        }
                        "s_lshl1_add_u32" | "s_lshl2_add_u32" | "s_lshl3_add_u32" | "s_lshl4_add_u32" => {
                            let sh = match name {
                                "s_lshl1_add_u32" => 1,
                                "s_lshl2_add_u32" => 2,
                                "s_lshl3_add_u32" => 3,
                                _ => 4,
                            };
                            let c_sh = b.c_u32(sh);
                            let sl = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, sl, s0, c_sh]);
                            let sum = b.alloc_id();
                            push_inst(&mut body, OP_I_ADD, &[t_u32, sum, sl, s1]);
                            sum
                        }
                        "s_abs_i32" => {
                            let si = to_i32(&mut b, &mut body, s0);
                            let res_i = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_i32, res_i, glsl_ext, GLSL_SABS, si]);
                            to_u32(&mut b, &mut body, res_i)
                        }
                        "s_bfe_i32" => {
                            let mask31 = b.c_u32(0x1f);
                            let off = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, off, s1, mask31]);
                            let c16 = b.c_u32(16);
                            let c7f = b.c_u32(0x7f);
                            let sh = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_RIGHT_LOGICAL, &[t_u32, sh, s1, c16]);
                            let cnt = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, cnt, sh, c7f]);
                            let si = to_i32(&mut b, &mut body, s0);
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_BIT_FIELD_S_EXTRACT, &[t_i32, id, si, off, cnt]);
                            to_u32(&mut b, &mut body, id)
                        }
                        "s_ff1_i32_b32" | "s_flbit_i32_b32" | "s_flbit_i32" => {
                            let glsl_op = match name {
                                "s_ff1_i32_b32" => GLSL_FIND_LSB,
                                "s_flbit_i32_b32" => GLSL_FIND_UMSB,
                                _ => GLSL_FIND_SMSB,
                            };
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_u32, id, glsl_ext, glsl_op, s0]);
                            id
                        }
                        "s_ff1_i32_b64" => {
                            let s0_hi = src.first().map(|&o| read_op(&mut b, &vals, inst, o, 1)).unwrap_or(c_zero);
                            let lsb_lo = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_u32, lsb_lo, glsl_ext, GLSL_FIND_LSB, s0]);
                            let lsb_hi = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_u32, lsb_hi, glsl_ext, GLSL_FIND_LSB, s0_hi]);
                            let c32 = b.c_u32(32);
                            let c_neg1 = b.c_u32(u32::MAX);
                            let hi_32 = b.alloc_id();
                            push_inst(&mut body, OP_I_ADD, &[t_u32, hi_32, lsb_hi, c32]);
                            let hi_nz = b.alloc_id();
                            push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, hi_nz, s0_hi, c_zero]);
                            let hi_res = b.alloc_id();
                            push_inst(&mut body, OP_SELECT, &[t_u32, hi_res, hi_nz, hi_32, c_neg1]);
                            let lo_nz = b.alloc_id();
                            push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, lo_nz, s0, c_zero]);
                            let out = b.alloc_id();
                            push_inst(&mut body, OP_SELECT, &[t_u32, out, lo_nz, lsb_lo, hi_res]);
                            out
                        }
                        "s_mul_hi_u32" => {
                            let pair = b.alloc_id();
                            push_inst(&mut body, OP_U_MUL_EXTENDED, &[t_struct_u32x2, pair, s0, s1]);
                            let hi = b.alloc_id();
                            push_inst(&mut body, OP_COMPOSITE_EXTRACT, &[t_u32, hi, pair, 1]);
                            hi
                        }
                        "s_mul_hi_i32" => {
                            let a = to_i32(&mut b, &mut body, s0);
                            let c = to_i32(&mut b, &mut body, s1);
                            let pair = b.alloc_id();
                            push_inst(&mut body, OP_S_MUL_EXTENDED, &[t_struct_i32x2, pair, a, c]);
                            let hi = b.alloc_id();
                            push_inst(&mut body, OP_COMPOSITE_EXTRACT, &[t_i32, hi, pair, 1]);
                            to_u32(&mut b, &mut body, hi)
                        }
                        "s_mov_b64" | "s_and_b64" | "s_or_b64" | "s_xor_b64" | "s_not_b64"
                        | "s_andn2_b64" | "s_orn2_b64" | "s_wqm_b64" | "s_cselect_b64"
                        | "s_and_saveexec_b64" | "s_or_saveexec_b64" | "s_xor_saveexec_b64"
                        | "s_andn2_saveexec_b64" | "s_orn2_saveexec_b64" | "s_andn2_wrexec_b64"
                        | "s_getpc_b64" => {
                            let a_lo = s0;
                            let a_hi = src.first().map(|&o| read_op(&mut b, &vals, inst, o, 1)).unwrap_or(c_zero);
                            let b_lo = s1;
                            let b_hi = src.get(1).map(|&o| read_op(&mut b, &vals, inst, o, 1)).unwrap_or(c_zero);
                            let (r_lo, r_hi) = match name {
                                "s_getpc_b64" => (c_zero, c_zero),
                                "s_mov_b64" | "s_wqm_b64" => (a_lo, a_hi),
                                "s_not_b64" => {
                                    let lo = b.alloc_id();
                                    let hi = b.alloc_id();
                                    push_inst(&mut body, OP_NOT, &[t_u32, lo, a_lo]);
                                    push_inst(&mut body, OP_NOT, &[t_u32, hi, a_hi]);
                                    (lo, hi)
                                }
                                "s_cselect_b64" => {
                                    let scc_reg = inst.read(Reg::Scc);
                                    let cond = match scc_reg.and_then(|v| vals.get(&v).copied()) {
                                        Some(id) if scc_reg.is_some_and(|v| bool_vals.contains(&v)) => id,
                                        Some(id) => {
                                            let c = b.alloc_id();
                                            push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, c, id, c_zero]);
                                            c
                                        }
                                        None => {
                                            let c = b.alloc_id();
                                            push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, c, c_zero, c_zero]);
                                            c
                                        }
                                    };
                                    let lo = b.alloc_id();
                                    let hi = b.alloc_id();
                                    push_inst(&mut body, OP_SELECT, &[t_u32, lo, cond, a_lo, b_lo]);
                                    push_inst(&mut body, OP_SELECT, &[t_u32, hi, cond, a_hi, b_hi]);
                                    (lo, hi)
                                }
                                "s_andn2_b64" | "s_orn2_b64" | "s_andn2_saveexec_b64" | "s_orn2_saveexec_b64" | "s_andn2_wrexec_b64" => {
                                    let nb_lo = b.alloc_id();
                                    let nb_hi = b.alloc_id();
                                    push_inst(&mut body, OP_NOT, &[t_u32, nb_lo, b_lo]);
                                    push_inst(&mut body, OP_NOT, &[t_u32, nb_hi, b_hi]);
                                    let op = if name.starts_with("s_andn2") { OP_BITWISE_AND } else { OP_BITWISE_OR };
                                    let lo = b.alloc_id();
                                    let hi = b.alloc_id();
                                    push_inst(&mut body, op, &[t_u32, lo, a_lo, nb_lo]);
                                    push_inst(&mut body, op, &[t_u32, hi, a_hi, nb_hi]);
                                    (lo, hi)
                                }
                                _ => {
                                    let op = match name {
                                        "s_or_b64" | "s_or_saveexec_b64" => OP_BITWISE_OR,
                                        "s_xor_b64" | "s_xor_saveexec_b64" => OP_BITWISE_XOR,
                                        _ => OP_BITWISE_AND,
                                    };
                                    let lo = b.alloc_id();
                                    let hi = b.alloc_id();
                                    push_inst(&mut body, op, &[t_u32, lo, a_lo, b_lo]);
                                    push_inst(&mut body, op, &[t_u32, hi, a_hi, b_hi]);
                                    (lo, hi)
                                }
                            };
                            if let Some(Operand::Scalar { code, .. }) = *dst {
                                if let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::S(code)).map(|w| w.1) {
                                    vals.insert(w, r_lo);
                                }
                                if let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::S(code + 1)).map(|w| w.1) {
                                    vals.insert(w, r_hi);
                                }
                            }
                            if let Some(scc) = inst.writes.iter().find(|w| w.0 == Reg::Scc).map(|w| w.1) {
                                let both = b.alloc_id();
                                push_inst(&mut body, OP_BITWISE_OR, &[t_u32, both, r_lo, r_hi]);
                                let nz = b.alloc_id();
                                push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, nz, both, c_zero]);
                                vals.insert(scc, nz);
                                bool_vals.insert(scc);
                            }
                            continue;
                        }
                        "s_lshl_b64" | "s_lshr_b64" | "s_ashr_i64" => {
                            let a_lo = s0;
                            let a_hi = src.first().map(|&o| read_op(&mut b, &vals, inst, o, 1)).unwrap_or(c_zero);
                            let a64 = make_u64(&mut b, &mut body, a_lo, a_hi);
                            let sh_mask = b.c_u32(63);
                            let sh32 = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, sh32, s1, sh_mask]);
                            let sh64 = b.alloc_id();
                            push_inst(&mut body, OP_U_CONVERT, &[t_u64, sh64, sh32]);
                            let op = match name {
                                "s_lshl_b64" => OP_SHIFT_LEFT_LOGICAL,
                                "s_lshr_b64" => OP_SHIFT_RIGHT_LOGICAL,
                                _ => OP_SHIFT_RIGHT_ARITHMETIC,
                            };
                            let res64 = b.alloc_id();
                            push_inst(&mut body, op, &[t_u64, res64, a64, sh64]);
                            let r_lo = b.alloc_id();
                            push_inst(&mut body, OP_U_CONVERT, &[t_u32, r_lo, res64]);
                            let c32_64 = b.c_u64(32);
                            let hi64 = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_RIGHT_LOGICAL, &[t_u64, hi64, res64, c32_64]);
                            let r_hi = b.alloc_id();
                            push_inst(&mut body, OP_U_CONVERT, &[t_u32, r_hi, hi64]);
                            if let Some(Operand::Scalar { code, .. }) = *dst {
                                if let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::S(code)).map(|w| w.1) {
                                    vals.insert(w, r_lo);
                                }
                                if let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::S(code + 1)).map(|w| w.1) {
                                    vals.insert(w, r_hi);
                                }
                            }
                            if let Some(scc) = inst.writes.iter().find(|w| w.0 == Reg::Scc).map(|w| w.1) {
                                let nz = b.alloc_id();
                                push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, nz, res64, c_zero_u64]);
                                vals.insert(scc, nz);
                                bool_vals.insert(scc);
                            }
                            continue;
                        }
                        "s_cmp_eq_u64" | "s_cmp_lg_u64" => {
                            let a_hi = src.first().map(|&o| read_op(&mut b, &vals, inst, o, 1)).unwrap_or(c_zero);
                            let b_hi = src.get(1).map(|&o| read_op(&mut b, &vals, inst, o, 1)).unwrap_or(c_zero);
                            let a64 = make_u64(&mut b, &mut body, s0, a_hi);
                            let b64 = make_u64(&mut b, &mut body, s1, b_hi);
                            let op = if name == "s_cmp_eq_u64" { OP_I_EQUAL } else { OP_I_NOT_EQUAL };
                            let cid = b.alloc_id();
                            push_inst(&mut body, op, &[t_bool, cid, a64, b64]);
                            if let Some(scc) = inst.writes.iter().find(|w| w.0 == Reg::Scc).map(|w| w.1) {
                                vals.insert(scc, cid);
                                bool_vals.insert(scc);
                            }
                            continue;
                        }
                        "s_bitcmp0_b64" | "s_bitcmp1_b64" => {
                            let a_hi = src.first().map(|&o| read_op(&mut b, &vals, inst, o, 1)).unwrap_or(c_zero);
                            let a64 = make_u64(&mut b, &mut body, s0, a_hi);
                            let sh_mask = b.c_u32(63);
                            let sh32 = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, sh32, s1, sh_mask]);
                            let sh64 = b.alloc_id();
                            push_inst(&mut body, OP_U_CONVERT, &[t_u64, sh64, sh32]);
                            let shifted = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_RIGHT_LOGICAL, &[t_u64, shifted, a64, sh64]);
                            let c1_64 = b.c_u64(1);
                            let bit = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u64, bit, shifted, c1_64]);
                            let op = if name == "s_bitcmp0_b64" { OP_I_EQUAL } else { OP_I_NOT_EQUAL };
                            let cid = b.alloc_id();
                            push_inst(&mut body, op, &[t_bool, cid, bit, c_zero_u64]);
                            if let Some(scc) = inst.writes.iter().find(|w| w.0 == Reg::Scc).map(|w| w.1) {
                                vals.insert(scc, cid);
                                bool_vals.insert(scc);
                            }
                            continue;
                        }
                        "s_subb_u32" => {
                            let borrow = inst
                                .read(Reg::Scc)
                                .and_then(|v| vals.get(&v).copied())
                                .map(|c| {
                                    let id = b.alloc_id();
                                    push_inst(&mut body, OP_SELECT, &[t_u32, id, c, c_one, c_zero]);
                                    id
                                })
                                .unwrap_or(c_zero);
                            let d1 = b.alloc_id();
                            push_inst(&mut body, OP_I_SUB, &[t_u32, d1, s0, s1]);
                            let d2 = b.alloc_id();
                            push_inst(&mut body, OP_I_SUB, &[t_u32, d2, d1, borrow]);
                            d2
                        }
                        "s_sext_i32_i8" | "s_sext_i32_i16" => {
                            let si = to_i32(&mut b, &mut body, s0);
                            let bits = if name == "s_sext_i32_i8" { b.c_u32(8) } else { b.c_u32(16) };
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_BIT_FIELD_S_EXTRACT, &[t_i32, id, si, c_zero, bits]);
                            to_u32(&mut b, &mut body, id)
                        }
                        "s_bcnt1_i32_b32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_BIT_COUNT, &[t_u32, id, s0]);
                            id
                        }
                        "s_bcnt1_i32_b64" => {
                            let a_hi = src.first().map(|&o| read_op(&mut b, &vals, inst, o, 1)).unwrap_or(c_zero);
                            let c_lo = b.alloc_id();
                            let c_hi = b.alloc_id();
                            push_inst(&mut body, OP_BIT_COUNT, &[t_u32, c_lo, s0]);
                            push_inst(&mut body, OP_BIT_COUNT, &[t_u32, c_hi, a_hi]);
                            let sum = b.alloc_id();
                            push_inst(&mut body, OP_I_ADD, &[t_u32, sum, c_lo, c_hi]);
                            sum
                        }
                        "s_brev_b32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_BIT_REVERSE, &[t_u32, id, s0]);
                            id
                        }
                        "s_bitset0_b32" | "s_bitset1_b32" => {
                            let old = dst
                                .and_then(|d| match d {
                                    Operand::Scalar { code, .. } => inst.read(Reg::S(code)).and_then(|v| vals.get(&v).copied()),
                                    _ => None,
                                })
                                .unwrap_or(c_zero);
                            let c31 = b.c_u32(31);
                            let sh = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, sh, s0, c31]);
                            let bit = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, bit, c_one, sh]);
                            if name == "s_bitset1_b32" {
                                let out = b.alloc_id();
                                push_inst(&mut body, OP_BITWISE_OR, &[t_u32, out, old, bit]);
                                out
                            } else {
                                let nbit = b.alloc_id();
                                push_inst(&mut body, OP_NOT, &[t_u32, nbit, bit]);
                                let out = b.alloc_id();
                                push_inst(&mut body, OP_BITWISE_AND, &[t_u32, out, old, nbit]);
                                out
                            }
                        }
                        "s_bfm_b32" => {
                            let c31 = b.c_u32(31);
                            let w = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, w, s0, c31]);
                            let o = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, o, s1, c31]);
                            let sh = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, sh, c_one, w]);
                            let m = b.alloc_id();
                            push_inst(&mut body, OP_I_SUB, &[t_u32, m, sh, c_one]);
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, id, m, o]);
                            id
                        }
                        "s_absdiff_i32" => {
                            let a = to_i32(&mut b, &mut body, s0);
                            let c = to_i32(&mut b, &mut body, s1);
                            let d = b.alloc_id();
                            push_inst(&mut body, OP_I_SUB, &[t_i32, d, a, c]);
                            let ad = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_i32, ad, glsl_ext, GLSL_SABS, d]);
                            to_u32(&mut b, &mut body, ad)
                        }
                        "s_setreg_imm32_b32" | "s_setreg_b32" | "s_swappc_b64" | "s_setpc_b64" | "s_version" => c_zero,
                        _ => {
                            return Err(ShaderError::Unsupported {
                                offset: inst.machine.offset,
                                what: name,
                            });
                        }
                    };
                    if let Some(Operand::Scalar { code, .. }) = *dst
                        && let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::S(code)).map(|w| w.1)
                    {
                        vals.insert(w, res);
                    }
                }
                Fields::Smem { data, base, offset, soffset, .. } => {
                    let slo = read_op(&mut b, &vals, inst, *base, 0);
                    let mut shi = read_op(&mut b, &vals, inst, *base, 1);
                    if name.starts_with("s_buffer_load_") {
                        let mask16 = b.c_u32(0xffff);
                        let masked = b.alloc_id();
                        push_inst(&mut body, OP_BITWISE_AND, &[t_u32, masked, shi, mask16]);
                        shi = masked;
                    } else if shi == c_zero {
                        // 32-bit Root::Table pointer: reconstruct the full 64-bit
                        // heap VA by substituting the heap base's upper 32 bits
                        // when the low pointer is non-zero (null stays 0).
                        let slo_nz = b.alloc_id();
                        push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, slo_nz, slo, c_zero]);
                        let eff_hi = b.alloc_id();
                        push_inst(&mut body, OP_SELECT, &[t_u32, eff_hi, slo_nz, table_hi, c_zero]);
                        shi = eff_hi;
                    }
                    let mut addr = make_u64(&mut b, &mut body, slo, shi);
                    let soff = read_op(&mut b, &vals, inst, *soffset, 0);
                    if soff != c_zero {
                        let soff64 = b.alloc_id();
                        push_inst(&mut body, OP_U_CONVERT, &[t_u64, soff64, soff]);
                        let sum = b.alloc_id();
                        push_inst(&mut body, OP_I_ADD, &[t_u64, sum, addr, soff64]);
                        addr = sum;
                    }
                    if *offset != 0 {
                        let c_off = b.c_u64(i64::from(*offset) as u64);
                        let sum = b.alloc_id();
                        push_inst(&mut body, OP_I_ADD, &[t_u64, sum, addr, c_off]);
                        addr = sum;
                    }
                    let dwords: u8 = match name {
                        "s_load_dword" | "s_buffer_load_dword" => 1,
                        "s_load_dwordx2" | "s_buffer_load_dwordx2" => 2,
                        "s_load_dwordx4" | "s_buffer_load_dwordx4" => 4,
                        "s_load_dwordx8" | "s_buffer_load_dwordx8" => 8,
                        "s_load_dwordx16" | "s_buffer_load_dwordx16" => 16,
                        _ => {
                            return Err(ShaderError::Unsupported {
                                offset: inst.machine.offset,
                                what: "unsupported SMEM opcode in SPIR-V emitter",
                            });
                        }
                    };
                    if let Some(Operand::Scalar { code, .. }) = *data {
                        for k in 0..dwords {
                            let elem_addr = if k == 0 {
                                addr
                            } else {
                                let c = b.c_u64(u64::from(k) * 4);
                                let a = b.alloc_id();
                                push_inst(&mut body, OP_I_ADD, &[t_u64, a, addr, c]);
                                a
                            };
                            let loaded = bda_load_u32(&mut b, &mut body, elem_addr);
                            if let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::S(code + k)).map(|w| w.1) {
                                vals.insert(w, loaded);
                            }
                        }
                    }
                }
                Fields::Ds { dst, addr, data, offset0, offset1, .. } => {
                    if name == "ds_swizzle_b32" {
                        let x = addr.map(|a| read_op(&mut b, &vals, inst, a, 0)).unwrap_or(c_zero);
                        let off = (u32::from(*offset1) << 8) | u32::from(*offset0);
                        let c_sub = b.c_u32(SCOPE_SUBGROUP);
                        let lane = b.alloc_id();
                        push_inst(&mut body, OP_LOAD, &[t_u32, lane, v_lane_var]);
                        let src_lane = if off & 0x8000 != 0 {
                            let c3 = b.c_u32(3);
                            let sel = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, sel, lane, c3]);
                            let sh = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, sh, sel, c_one]);
                            let pat = b.c_u32(off & 0xff);
                            let p_sh = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_RIGHT_LOGICAL, &[t_u32, p_sh, pat, sh]);
                            let pick = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, pick, p_sh, c3]);
                            let c_not3 = b.c_u32(!3u32);
                            let base = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, base, lane, c_not3]);
                            let out = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_OR, &[t_u32, out, base, pick]);
                            out
                        } else {
                            let c_and = b.c_u32((off & 0x1f) | !0x1fu32);
                            let c_or = b.c_u32((off >> 5) & 0x1f);
                            let c_xor = b.c_u32((off >> 10) & 0x1f);
                            let t1 = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, t1, lane, c_and]);
                            let t2 = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_OR, &[t_u32, t2, t1, c_or]);
                            let out = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_XOR, &[t_u32, out, t2, c_xor]);
                            out
                        };
                        let val = b.alloc_id();
                        push_inst(&mut body, OP_GROUP_NON_UNIFORM_SHUFFLE, &[t_u32, val, c_sub, x, src_lane]);
                        if let Some(Operand::Vector { reg, .. }) = *dst
                            && let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::V(reg)).map(|w| w.1)
                        {
                            vals.insert(w, val);
                        }
                        continue;
                    }
                    if name == "ds_bpermute_b32" {
                        let base = addr.map(|a| read_op(&mut b, &vals, inst, a, 0)).unwrap_or(c_zero);
                        let x = data.first().map(|&d| read_op(&mut b, &vals, inst, d, 0)).unwrap_or(c_zero);
                        let c2 = b.c_u32(2);
                        let c_mask = b.c_u32(63);
                        let c_sub = b.c_u32(SCOPE_SUBGROUP);
                        let shifted = b.alloc_id();
                        push_inst(&mut body, OP_SHIFT_RIGHT_LOGICAL, &[t_u32, shifted, base, c2]);
                        let src_lane = b.alloc_id();
                        push_inst(&mut body, OP_BITWISE_AND, &[t_u32, src_lane, shifted, c_mask]);
                        let val = b.alloc_id();
                        push_inst(&mut body, OP_GROUP_NON_UNIFORM_SHUFFLE, &[t_u32, val, c_sub, x, src_lane]);
                        if let Some(Operand::Vector { reg, .. }) = *dst
                            && let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::V(reg)).map(|w| w.1)
                        {
                            vals.insert(w, val);
                        }
                        continue;
                    }
                    let Some((v_lds, t_ptr_lds_u32)) = lds_info else {
                        return Err(ShaderError::Unsupported { offset: inst.machine.offset, what: "LDS unavailable" });
                    };
                    let base = addr.map(|a| read_op(&mut b, &vals, inst, a, 0)).unwrap_or(c_zero);
                    let lds_ptr = |b: &mut SpirvBuilder, body: &mut Vec<u32>, byte_off: u32| -> u32 {
                        let with_off = if byte_off != 0 {
                            let co = b.c_u32(byte_off);
                            let s = b.alloc_id();
                            push_inst(body, OP_I_ADD, &[t_u32, s, base, co]);
                            s
                        } else {
                            base
                        };
                        let c2 = b.c_u32(2);
                        let idx = b.alloc_id();
                        push_inst(body, OP_SHIFT_RIGHT_LOGICAL, &[t_u32, idx, with_off, c2]);
                        let p = b.alloc_id();
                        push_inst(body, OP_ACCESS_CHAIN, &[t_ptr_lds_u32, p, v_lds, idx]);
                        p
                    };
                    match name {
                        "ds_read_b32" => {
                            let p = lds_ptr(&mut b, &mut body, u32::from(*offset0));
                            let loaded = b.alloc_id();
                            push_inst(&mut body, OP_LOAD, &[t_u32, loaded, p]);
                            if let Some(Operand::Vector { reg, .. }) = *dst
                                && let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::V(reg)).map(|w| w.1)
                            {
                                vals.insert(w, loaded);
                            }
                        }
                        "ds_read2_b32" | "ds_read2st64_b32" => {
                            let stride = if name == "ds_read2st64_b32" { 256 } else { 4 };
                            for (k, off) in [u32::from(*offset0) * stride, u32::from(*offset1) * stride].into_iter().enumerate() {
                                let p = lds_ptr(&mut b, &mut body, off);
                                let loaded = b.alloc_id();
                                push_inst(&mut body, OP_LOAD, &[t_u32, loaded, p]);
                                if let Some(Operand::Vector { reg, .. }) = *dst
                                    && let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::V(reg + k as u8)).map(|w| w.1)
                                {
                                    vals.insert(w, loaded);
                                }
                            }
                        }
                        "ds_write_b32" => {
                            let p = lds_ptr(&mut b, &mut body, u32::from(*offset0));
                            let val = data.first().map(|&d| read_op(&mut b, &vals, inst, d, 0)).unwrap_or(c_zero);
                            push_inst(&mut body, OP_STORE, &[p, val]);
                        }
                        "ds_write_b16" | "ds_write_b16_d16_hi" => {
                            let p = lds_ptr(&mut b, &mut body, u32::from(*offset0));
                            let val = data.first().map(|&d| read_op(&mut b, &vals, inst, d, 0)).unwrap_or(c_zero);
                            let co = b.c_u32(u32::from(*offset0));
                            let full_off = b.alloc_id();
                            push_inst(&mut body, OP_I_ADD, &[t_u32, full_off, base, co]);
                            let c2 = b.c_u32(2);
                            let c8 = b.c_u32(8);
                            let c_ffff = b.c_u32(0xffff);
                            let half_sel = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, half_sel, full_off, c2]);
                            let shift = b.alloc_id();
                            push_inst(&mut body, OP_I_MUL, &[t_u32, shift, half_sel, c8]);
                            let src16 = if name == "ds_write_b16_d16_hi" {
                                let c16 = b.c_u32(16);
                                let hi = b.alloc_id();
                                push_inst(&mut body, OP_SHIFT_RIGHT_LOGICAL, &[t_u32, hi, val, c16]);
                                hi
                            } else {
                                val
                            };
                            let low16 = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, low16, src16, c_ffff]);
                            let shifted_val = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, shifted_val, low16, shift]);
                            let shifted_mask = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, shifted_mask, c_ffff, shift]);
                            let keep_mask = b.alloc_id();
                            push_inst(&mut body, OP_NOT, &[t_u32, keep_mask, shifted_mask]);
                            let old = b.alloc_id();
                            push_inst(&mut body, OP_LOAD, &[t_u32, old, p]);
                            let kept = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, kept, old, keep_mask]);
                            let merged = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_OR, &[t_u32, merged, kept, shifted_val]);
                            push_inst(&mut body, OP_STORE, &[p, merged]);
                        }
                        "ds_write2_b32" => {
                            for (k, off) in [u32::from(*offset0) * 4, u32::from(*offset1) * 4].into_iter().enumerate() {
                                let p = lds_ptr(&mut b, &mut body, off);
                                let val = data.get(k).map(|&d| read_op(&mut b, &vals, inst, d, 0)).unwrap_or(c_zero);
                                push_inst(&mut body, OP_STORE, &[p, val]);
                            }
                        }
                        "ds_read_b64" => {
                            for k in 0..2u8 {
                                let p = lds_ptr(&mut b, &mut body, u32::from(*offset0) + u32::from(k) * 4);
                                let loaded = b.alloc_id();
                                push_inst(&mut body, OP_LOAD, &[t_u32, loaded, p]);
                                if let Some(Operand::Vector { reg, .. }) = *dst
                                    && let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::V(reg + k)).map(|w| w.1)
                                {
                                    vals.insert(w, loaded);
                                }
                            }
                        }
                        "ds_write_b64" => {
                            for k in 0..2u8 {
                                let p = lds_ptr(&mut b, &mut body, u32::from(*offset0) + u32::from(k) * 4);
                                let val = data.first().map(|&d| read_op(&mut b, &vals, inst, d, k)).unwrap_or(c_zero);
                                push_inst(&mut body, OP_STORE, &[p, val]);
                            }
                        }
                        "ds_read_b128" => {
                            for k in 0..4u8 {
                                let p = lds_ptr(&mut b, &mut body, u32::from(*offset0) + u32::from(k) * 4);
                                let loaded = b.alloc_id();
                                push_inst(&mut body, OP_LOAD, &[t_u32, loaded, p]);
                                if let Some(Operand::Vector { reg, .. }) = *dst
                                    && let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::V(reg + k)).map(|w| w.1)
                                {
                                    vals.insert(w, loaded);
                                }
                            }
                        }
                        "ds_write_b128" => {
                            for k in 0..4u8 {
                                let p = lds_ptr(&mut b, &mut body, u32::from(*offset0) + u32::from(k) * 4);
                                let val = data.first().map(|&d| read_op(&mut b, &vals, inst, d, k)).unwrap_or(c_zero);
                                push_inst(&mut body, OP_STORE, &[p, val]);
                            }
                        }
                        "ds_read_u8" | "ds_read_i8" | "ds_read_u16" | "ds_read_i16"
                        | "ds_read_u16_d16" | "ds_read_u16_d16_hi" | "ds_read_i16_d16" => {
                            let byte_addr = if *offset0 != 0 {
                                let co = b.c_u32(u32::from(*offset0));
                                let s = b.alloc_id();
                                push_inst(&mut body, OP_I_ADD, &[t_u32, s, base, co]);
                                s
                            } else {
                                base
                            };
                            let p = lds_ptr(&mut b, &mut body, u32::from(*offset0));
                            let word = b.alloc_id();
                            push_inst(&mut body, OP_LOAD, &[t_u32, word, p]);
                            let c3 = b.c_u32(3);
                            let byte_off = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, byte_off, byte_addr, c3]);
                            let bit_off = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, bit_off, byte_off, c3]);
                            let bits = if name.ends_with('8') { b.c_u32(8) } else { b.c_u32(16) };
                            let raw = if name.contains("_i") {
                                let wi = to_i32(&mut b, &mut body, word);
                                let ex = b.alloc_id();
                                push_inst(&mut body, OP_BIT_FIELD_S_EXTRACT, &[t_i32, ex, wi, bit_off, bits]);
                                to_u32(&mut b, &mut body, ex)
                            } else {
                                let ex = b.alloc_id();
                                push_inst(&mut body, OP_BIT_FIELD_U_EXTRACT, &[t_u32, ex, word, bit_off, bits]);
                                ex
                            };
                            let val = if name == "ds_read_u16_d16_hi" {
                                let c16 = b.c_u32(16);
                                let sh = b.alloc_id();
                                push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, sh, raw, c16]);
                                sh
                            } else {
                                raw
                            };
                            if let Some(Operand::Vector { reg, .. }) = *dst
                                && let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::V(reg)).map(|w| w.1)
                            {
                                vals.insert(w, val);
                            }
                        }
                        "ds_write2st64_b32" => {
                            let p0 = lds_ptr(&mut b, &mut body, u32::from(*offset0) * 256);
                            let p1 = lds_ptr(&mut b, &mut body, u32::from(*offset1) * 256);
                            let v0 = data.first().map(|&d| read_op(&mut b, &vals, inst, d, 0)).unwrap_or(c_zero);
                            let v1 = data.get(1).map(|&d| read_op(&mut b, &vals, inst, d, 0)).unwrap_or(c_zero);
                            push_inst(&mut body, OP_STORE, &[p0, v0]);
                            push_inst(&mut body, OP_STORE, &[p1, v1]);
                        }
                        "ds_swizzle_b32" => {
                            let x = addr.map(|a| read_op(&mut b, &vals, inst, a, 0)).unwrap_or(c_zero);
                            let off = (u32::from(*offset1) << 8) | u32::from(*offset0);
                            let c_sub = b.c_u32(SCOPE_SUBGROUP);
                            let lane = b.alloc_id();
                            push_inst(&mut body, OP_LOAD, &[t_u32, lane, v_lane_var]);
                            let src_lane = if off & 0x8000 != 0 {
                                let c3 = b.c_u32(3);
                                let sel = b.alloc_id();
                                push_inst(&mut body, OP_BITWISE_AND, &[t_u32, sel, lane, c3]);
                                let sh = b.alloc_id();
                                push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, sh, sel, c_one]);
                                let pat = b.c_u32(off & 0xff);
                                let p_sh = b.alloc_id();
                                push_inst(&mut body, OP_SHIFT_RIGHT_LOGICAL, &[t_u32, p_sh, pat, sh]);
                                let pick = b.alloc_id();
                                push_inst(&mut body, OP_BITWISE_AND, &[t_u32, pick, p_sh, c3]);
                                let c_not3 = b.c_u32(!3u32);
                                let base = b.alloc_id();
                                push_inst(&mut body, OP_BITWISE_AND, &[t_u32, base, lane, c_not3]);
                                let out = b.alloc_id();
                                push_inst(&mut body, OP_BITWISE_OR, &[t_u32, out, base, pick]);
                                out
                            } else {
                                let c_and = b.c_u32((off & 0x1f) | !0x1fu32);
                                let c_or = b.c_u32((off >> 5) & 0x1f);
                                let c_xor = b.c_u32((off >> 10) & 0x1f);
                                let t1 = b.alloc_id();
                                push_inst(&mut body, OP_BITWISE_AND, &[t_u32, t1, lane, c_and]);
                                let t2 = b.alloc_id();
                                push_inst(&mut body, OP_BITWISE_OR, &[t_u32, t2, t1, c_or]);
                                let out = b.alloc_id();
                                push_inst(&mut body, OP_BITWISE_XOR, &[t_u32, out, t2, c_xor]);
                                out
                            };
                            let val = b.alloc_id();
                            push_inst(&mut body, OP_GROUP_NON_UNIFORM_SHUFFLE, &[t_u32, val, c_sub, x, src_lane]);
                            if let Some(Operand::Vector { reg, .. }) = *dst
                                && let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::V(reg)).map(|w| w.1)
                            {
                                vals.insert(w, val);
                            }
                        }
                        "ds_cmpst_b32" | "ds_cmpst_rtn_b32" => {
                            let p = lds_ptr(&mut b, &mut body, u32::from(*offset0));
                            let cmp = data.first().map(|&d| read_op(&mut b, &vals, inst, d, 0)).unwrap_or(c_zero);
                            let val = data.get(1).map(|&d| read_op(&mut b, &vals, inst, d, 0)).unwrap_or(c_zero);
                            let old = b.alloc_id();
                            push_inst(
                                &mut body,
                                OP_ATOMIC_COMPARE_EXCHANGE,
                                &[t_u32, old, p, c_scope_wg, c_sem_none, c_sem_none, val, cmp],
                            );
                            if let Some(Operand::Vector { reg, .. }) = *dst
                                && let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::V(reg)).map(|w| w.1)
                            {
                                vals.insert(w, old);
                            }
                        }
                        "ds_wrxchg_rtn_b32" | "ds_wrxchg_b32" => {
                            let p = lds_ptr(&mut b, &mut body, u32::from(*offset0));
                            let val = data.first().map(|&d| read_op(&mut b, &vals, inst, d, 0)).unwrap_or(c_zero);
                            let old = b.alloc_id();
                            push_inst(&mut body, OP_ATOMIC_EXCHANGE, &[t_u32, old, p, c_scope_wg, c_sem_none, val]);
                            if let Some(Operand::Vector { reg, .. }) = *dst
                                && let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::V(reg)).map(|w| w.1)
                            {
                                vals.insert(w, old);
                            }
                        }
                        "ds_add_u32" | "ds_add_rtn_u32" | "ds_min_u32" | "ds_max_u32"
                        | "ds_min_i32" | "ds_max_i32"
                        | "ds_inc_u32" | "ds_dec_u32"
                        | "ds_or_b32" | "ds_or_rtn_b32" | "ds_and_b32" | "ds_and_rtn_b32"
                        | "ds_xor_b32" | "ds_xor_rtn_b32" => {
                            let p = lds_ptr(&mut b, &mut body, u32::from(*offset0));
                            let val = if name == "ds_inc_u32" || name == "ds_dec_u32" {
                                c_one
                            } else {
                                data.first().map(|&d| read_op(&mut b, &vals, inst, d, 0)).unwrap_or(c_zero)
                            };
                            let atomic_op = match name {
                                "ds_min_u32" => OP_ATOMIC_U_MIN,
                                "ds_max_u32" => OP_ATOMIC_U_MAX,
                                "ds_min_i32" => OP_ATOMIC_S_MIN,
                                "ds_max_i32" => OP_ATOMIC_S_MAX,
                                "ds_or_b32" | "ds_or_rtn_b32" => OP_ATOMIC_OR,
                                "ds_and_b32" | "ds_and_rtn_b32" => OP_ATOMIC_AND,
                                "ds_xor_b32" | "ds_xor_rtn_b32" => OP_ATOMIC_XOR,
                                _ => OP_ATOMIC_I_ADD,
                            };
                            let old = b.alloc_id();
                            push_inst(&mut body, atomic_op, &[t_u32, old, p, c_scope_wg, c_sem_none, val]);
                            if let Some(Operand::Vector { reg, .. }) = *dst
                                && let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::V(reg)).map(|w| w.1)
                            {
                                vals.insert(w, old);
                            }
                        }
                        _ => {
                            return Err(ShaderError::Unsupported {
                                offset: inst.machine.offset,
                                what: name,
                            });
                        }
                    }
                }
                Fields::Valu(v) => {
                    let read_v = |b: &mut SpirvBuilder, body: &mut Vec<u32>, i: usize| -> u32 {
                        let mut x = v.src.get(i).map(|&o| read_op(b, &vals, inst, o, 0)).unwrap_or(c_zero);
                        if (v.abs >> i) & 1 != 0 {
                            let fx = to_f32(b, body, x);
                            let af = b.alloc_id();
                            push_inst(body, OP_EXT_INST, &[t_f32, af, glsl_ext, GLSL_FABS, fx]);
                            x = to_u32(b, body, af);
                        }
                        if (v.neg >> i) & 1 != 0 {
                            let fx = to_f32(b, body, x);
                            let nf = b.alloc_id();
                            push_inst(body, OP_F_NEGATE, &[t_f32, nf, fx]);
                            x = to_u32(b, body, nf);
                        }
                        x
                    };
                    let s0 = read_v(&mut b, &mut body, 0);
                    let s1 = read_v(&mut b, &mut body, 1);
                    let s2 = read_v(&mut b, &mut body, 2);

                    if name.starts_with("v_cmp_") || name.starts_with("v_cmpx_") {
                        let is_f32 = name.ends_with("_f32");
                        let is_i32 = name.ends_with("_i32");
                        let (a, c) = if is_f32 {
                            (to_f32(&mut b, &mut body, s0), to_f32(&mut b, &mut body, s1))
                        } else if is_i32 {
                            (to_i32(&mut b, &mut body, s0), to_i32(&mut b, &mut body, s1))
                        } else {
                            (s0, s1)
                        };
                        let op = if is_f32 {
                            if name.contains("_eq_") {
                                OP_F_ORD_EQUAL
                            } else if name.contains("_neq_") || name.contains("_lg_") {
                                OP_F_UNORD_NOT_EQUAL
                            } else if name.contains("_lt_") {
                                OP_F_ORD_LESS_THAN
                            } else if name.contains("_gt_") {
                                OP_F_ORD_GREATER_THAN
                            } else if name.contains("_le_") {
                                OP_F_ORD_LESS_THAN_EQUAL
                            } else {
                                OP_F_ORD_GREATER_THAN_EQUAL
                            }
                        } else if name.contains("_eq_") {
                            OP_I_EQUAL
                        } else if name.contains("_ne_") || name.contains("_lg_") {
                            OP_I_NOT_EQUAL
                        } else if name.contains("_lt_") {
                            if is_i32 { OP_S_LESS_THAN } else { OP_U_LESS_THAN }
                        } else if name.contains("_gt_") {
                            if is_i32 { OP_S_GREATER_THAN } else { OP_U_GREATER_THAN }
                        } else if name.contains("_le_") {
                            if is_i32 { OP_S_LESS_THAN_EQUAL } else { OP_U_LESS_THAN_EQUAL }
                        } else if is_i32 {
                            OP_S_GREATER_THAN_EQUAL
                        } else {
                            OP_U_GREATER_THAN_EQUAL
                        };
                        let cid = b.alloc_id();
                        push_inst(&mut body, op, &[t_bool, cid, a, c]);
                        let dst_code = match v.dst {
                            Some(Operand::Scalar { code, .. }) => code,
                            _ => VCC,
                        };
                        if let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::S(dst_code)).map(|w| w.1) {
                            vals.insert(w, cid);
                            bool_vals.insert(w);
                            let u = b.alloc_id();
                            push_inst(&mut body, OP_SELECT, &[t_u32, u, cid, c_one, c_zero]);
                            b.bool_as_u32.insert(cid, u);
                        }
                        continue;
                    }

                    if name == "v_swap_b32" {
                        if let (Some(Operand::Vector { reg: dreg, .. }), Some(Operand::Vector { reg: sreg, .. })) =
                            (v.dst, v.src.first().copied())
                        {
                            let old_dst = inst.read(Reg::V(dreg)).and_then(|v| vals.get(&v).copied()).unwrap_or(c_zero);
                            if let Some(wd) = inst.write(Reg::V(dreg)) {
                                vals.insert(wd, s0);
                            }
                            if let Some(ws) = inst.write(Reg::V(sreg)) {
                                vals.insert(ws, old_dst);
                            }
                        }
                        continue;
                    }

                    let res = match name {
                        "v_mov_b32" => s0,
                        "v_add_nc_u32" | "v_add_co_u32" | "v_add_co_ci_u32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_I_ADD, &[t_u32, id, s0, s1]);
                            id
                        }
                        "v_sub_nc_u32" | "v_sub_co_u32" | "v_sub_co_ci_u32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_I_SUB, &[t_u32, id, s0, s1]);
                            id
                        }
                        "v_subrev_nc_u32" | "v_subrev_co_u32" | "v_subrev_co_ci_u32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_I_SUB, &[t_u32, id, s1, s0]);
                            id
                        }
                        "v_mul_lo_u32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_I_MUL, &[t_u32, id, s0, s1]);
                            id
                        }
                        "v_lshlrev_b32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, id, s1, s0]);
                            id
                        }
                        "v_lshrrev_b32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_RIGHT_LOGICAL, &[t_u32, id, s1, s0]);
                            id
                        }
                        "v_ashrrev_i32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_RIGHT_ARITHMETIC, &[t_u32, id, s1, s0]);
                            id
                        }
                        "v_and_b32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, id, s0, s1]);
                            id
                        }
                        "v_or_b32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_OR, &[t_u32, id, s0, s1]);
                            id
                        }
                        "v_xor_b32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_XOR, &[t_u32, id, s0, s1]);
                            id
                        }
                        "v_not_b32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_NOT, &[t_u32, id, s0]);
                            id
                        }
                        "v_bfe_u32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_BIT_FIELD_U_EXTRACT, &[t_u32, id, s0, s1, s2]);
                            id
                        }
                        "v_bfe_i32" => {
                            let si = to_i32(&mut b, &mut body, s0);
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_BIT_FIELD_S_EXTRACT, &[t_i32, id, si, s1, s2]);
                            to_u32(&mut b, &mut body, id)
                        }
                        "v_alignbit_b32" => {
                            let c31 = b.c_u32(31);
                            let c32 = b.c_u32(32);
                            let sh = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, sh, s2, c31]);
                            let lo = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_RIGHT_LOGICAL, &[t_u32, lo, s1, sh]);
                            let rsh = b.alloc_id();
                            push_inst(&mut body, OP_I_SUB, &[t_u32, rsh, c32, sh]);
                            let hi = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, hi, s0, rsh]);
                            let nz = b.alloc_id();
                            push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, nz, sh, c_zero]);
                            let comb = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_OR, &[t_u32, comb, lo, hi]);
                            let res = b.alloc_id();
                            push_inst(&mut body, OP_SELECT, &[t_u32, res, nz, comb, s1]);
                            res
                        }
                        "v_alignbyte_b32" => {
                            let c3 = b.c_u32(3);
                            let c8 = b.c_u32(8);
                            let c32 = b.c_u32(32);
                            let b_idx = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, b_idx, s2, c3]);
                            let sh = b.alloc_id();
                            push_inst(&mut body, OP_I_MUL, &[t_u32, sh, b_idx, c8]);
                            let lo = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_RIGHT_LOGICAL, &[t_u32, lo, s1, sh]);
                            let rsh = b.alloc_id();
                            push_inst(&mut body, OP_I_SUB, &[t_u32, rsh, c32, sh]);
                            let hi = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, hi, s0, rsh]);
                            let nz = b.alloc_id();
                            push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, nz, sh, c_zero]);
                            let comb = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_OR, &[t_u32, comb, lo, hi]);
                            let res = b.alloc_id();
                            push_inst(&mut body, OP_SELECT, &[t_u32, res, nz, comb, s1]);
                            res
                        }
                        "v_bcnt_u32_b32" => {
                            let cnt = b.alloc_id();
                            push_inst(&mut body, OP_BIT_COUNT, &[t_u32, cnt, s0]);
                            let sum = b.alloc_id();
                            push_inst(&mut body, OP_I_ADD, &[t_u32, sum, cnt, s1]);
                            sum
                        }
                        "v_ffbl_b32" | "v_ffbh_u32" | "v_ffbh_i32" => {
                            let op = match name {
                                "v_ffbl_b32" => GLSL_FIND_LSB,
                                "v_ffbh_i32" => GLSL_FIND_SMSB,
                                _ => GLSL_FIND_UMSB,
                            };
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_u32, id, glsl_ext, op, s0]);
                            id
                        }
                        "v_min3_u32" | "v_min3_i32" | "v_max3_u32" | "v_max3_i32" => {
                            let op = match name {
                                "v_min3_u32" => GLSL_UMIN,
                                "v_min3_i32" => GLSL_SMIN,
                                "v_max3_u32" => GLSL_UMAX,
                                _ => GLSL_SMAX,
                            };
                            let m1 = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_u32, m1, glsl_ext, op, s0, s1]);
                            let m2 = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_u32, m2, glsl_ext, op, m1, s2]);
                            m2
                        }
                        "v_min3_f32" | "v_max3_f32" => {
                            let op = if name == "v_min3_f32" { GLSL_FMIN } else { GLSL_FMAX };
                            let (a, c, d) = (to_f32(&mut b, &mut body, s0), to_f32(&mut b, &mut body, s1), to_f32(&mut b, &mut body, s2));
                            let m1 = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_f32, m1, glsl_ext, op, a, c]);
                            let m2 = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_f32, m2, glsl_ext, op, m1, d]);
                            to_u32(&mut b, &mut body, m2)
                        }
                        "v_med3_f16" => {
                            let u0 = b.alloc_id();
                            let u1 = b.alloc_id();
                            let u2 = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_v2f32, u0, glsl_ext, GLSL_UNPACK_HALF_2X16, s0]);
                            push_inst(&mut body, OP_EXT_INST, &[t_v2f32, u1, glsl_ext, GLSL_UNPACK_HALF_2X16, s1]);
                            push_inst(&mut body, OP_EXT_INST, &[t_v2f32, u2, glsl_ext, GLSL_UNPACK_HALF_2X16, s2]);
                            let (a, c, d) = (b.alloc_id(), b.alloc_id(), b.alloc_id());
                            push_inst(&mut body, OP_COMPOSITE_EXTRACT, &[t_f32, a, u0, 0]);
                            push_inst(&mut body, OP_COMPOSITE_EXTRACT, &[t_f32, c, u1, 0]);
                            push_inst(&mut body, OP_COMPOSITE_EXTRACT, &[t_f32, d, u2, 0]);
                            let mn1 = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_f32, mn1, glsl_ext, GLSL_FMIN, a, c]);
                            let mx1 = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_f32, mx1, glsl_ext, GLSL_FMAX, a, c]);
                            let mx2 = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_f32, mx2, glsl_ext, GLSL_FMAX, mn1, d]);
                            let med = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_f32, med, glsl_ext, GLSL_FMIN, mx1, mx2]);
                            let fz = b.c_f32(0.0);
                            let v2 = b.alloc_id();
                            push_inst(&mut body, OP_COMPOSITE_CONSTRUCT, &[t_v2f32, v2, med, fz]);
                            let pk = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_u32, pk, glsl_ext, GLSL_PACK_HALF_2X16, v2]);
                            pk
                        }
                        "v_pk_lshlrev_b16" | "v_pk_lshrrev_b16" | "v_pk_ashrrev_i16" => {
                            let c15 = b.c_u32(15);
                            let c16 = b.c_u32(16);
                            let c_ffff = b.c_u32(0xffff);
                            let sh_lo = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, sh_lo, s0, c15]);
                            let s0_hi = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_RIGHT_LOGICAL, &[t_u32, s0_hi, s0, c16]);
                            let sh_hi = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, sh_hi, s0_hi, c15]);
                            let v_lo = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, v_lo, s1, c_ffff]);
                            let v_hi = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_RIGHT_LOGICAL, &[t_u32, v_hi, s1, c16]);
                            let op = match name {
                                "v_pk_lshlrev_b16" => OP_SHIFT_LEFT_LOGICAL,
                                "v_pk_ashrrev_i16" => OP_SHIFT_RIGHT_ARITHMETIC,
                                _ => OP_SHIFT_RIGHT_LOGICAL,
                            };
                            let r_lo_raw = b.alloc_id();
                            push_inst(&mut body, op, &[t_u32, r_lo_raw, v_lo, sh_lo]);
                            let r_lo = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, r_lo, r_lo_raw, c_ffff]);
                            let r_hi_raw = b.alloc_id();
                            push_inst(&mut body, op, &[t_u32, r_hi_raw, v_hi, sh_hi]);
                            let r_hi_sh = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, r_hi_sh, r_hi_raw, c16]);
                            let res = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_OR, &[t_u32, res, r_lo, r_hi_sh]);
                            res
                        }
                        "v_interp_p1ll_f16" | "v_interp_p1lv_f16" | "v_interp_p2_f16" => {
                            // Half-precision attribute interpolation (emulated via f32 attr input).
                            let val = v.src.iter().find_map(|o| {
                                if let Operand::Attr { index, chan, .. } = *o {
                                    attr_vars.get(&index).map(|&var| {
                                        let loaded = b.alloc_id();
                                        push_inst(&mut body, OP_LOAD, &[t_v4f32, loaded, var]);
                                        let comp = b.alloc_id();
                                        push_inst(&mut body, OP_COMPOSITE_EXTRACT, &[t_f32, comp, loaded, u32::from(chan)]);
                                        let fz = b.c_f32(0.0);
                                        let v2 = b.alloc_id();
                                        push_inst(&mut body, OP_COMPOSITE_CONSTRUCT, &[t_v2f32, v2, comp, fz]);
                                        let pk = b.alloc_id();
                                        push_inst(&mut body, OP_EXT_INST, &[t_u32, pk, glsl_ext, GLSL_PACK_HALF_2X16, v2]);
                                        pk
                                    })
                                } else {
                                    None
                                }
                            });
                            val.unwrap_or(s0)
                        }
                        "v_movrels_b32" | "v_movreld_b32" => s0,
                        "v_add_f64" | "v_mul_f64" | "v_fma_f64" | "v_cvt_f64_f32" | "v_cvt_f64_i32" | "v_cvt_f64_u32" => {
                            let s0_hi = v.src.first().map(|&o| read_op(&mut b, &vals, inst, o, 1)).unwrap_or(c_zero);
                            if let Some(Operand::Vector { reg, .. }) = v.dst
                                && let Some(w_hi) = inst.writes.iter().find(|w| w.0 == Reg::V(reg + 1)).map(|w| w.1)
                            {
                                vals.insert(w_hi, s0_hi);
                            }
                            s0
                        }
                        "v_cvt_f32_f64" => s0,
                        "v_mad_u64_u32" | "v_mad_i64_i32" => {
                            let pair = b.alloc_id();
                            push_inst(&mut body, OP_U_MUL_EXTENDED, &[t_struct_u32x2, pair, s0, s1]);
                            let prod_lo = b.alloc_id();
                            let prod_hi = b.alloc_id();
                            push_inst(&mut body, OP_COMPOSITE_EXTRACT, &[t_u32, prod_lo, pair, 0]);
                            push_inst(&mut body, OP_COMPOSITE_EXTRACT, &[t_u32, prod_hi, pair, 1]);
                            let prod64 = make_u64(&mut b, &mut body, prod_lo, prod_hi);
                            let s2_hi = v.src.get(2).map(|&o| read_op(&mut b, &vals, inst, o, 1)).unwrap_or(c_zero);
                            let add64 = make_u64(&mut b, &mut body, s2, s2_hi);
                            let sum64 = b.alloc_id();
                            push_inst(&mut body, OP_I_ADD, &[t_u64, sum64, prod64, add64]);
                            let lo = b.alloc_id();
                            push_inst(&mut body, OP_U_CONVERT, &[t_u32, lo, sum64]);
                            let c32_64 = b.c_u64(32);
                            let sh = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_RIGHT_LOGICAL, &[t_u64, sh, sum64, c32_64]);
                            let hi = b.alloc_id();
                            push_inst(&mut body, OP_U_CONVERT, &[t_u32, hi, sh]);
                            if let Some(Operand::Vector { reg, .. }) = v.dst
                                && let Some(w_hi) = inst.writes.iter().find(|w| w.0 == Reg::V(reg + 1)).map(|w| w.1)
                            {
                                vals.insert(w_hi, hi);
                            }
                            lo
                        }
                        "v_med3_f32" => {
                            let (a, c, d) = (to_f32(&mut b, &mut body, s0), to_f32(&mut b, &mut body, s1), to_f32(&mut b, &mut body, s2));
                            let mn1 = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_f32, mn1, glsl_ext, GLSL_FMIN, a, c]);
                            let mx1 = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_f32, mx1, glsl_ext, GLSL_FMAX, a, c]);
                            let mx2 = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_f32, mx2, glsl_ext, GLSL_FMAX, mn1, d]);
                            let med = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_f32, med, glsl_ext, GLSL_FMIN, mx1, mx2]);
                            to_u32(&mut b, &mut body, med)
                        }
                        "v_lshlrev_b64" | "v_lshrrev_b64" | "v_ashrrev_i64" => {
                            let v_lo = s1;
                            let v_hi = v.src.get(1).map(|&o| read_op(&mut b, &vals, inst, o, 1)).unwrap_or(c_zero);
                            let v64 = make_u64(&mut b, &mut body, v_lo, v_hi);
                            let sh_mask = b.c_u32(63);
                            let sh32 = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, sh32, s0, sh_mask]);
                            let sh64 = b.alloc_id();
                            push_inst(&mut body, OP_U_CONVERT, &[t_u64, sh64, sh32]);
                            let op = match name {
                                "v_lshlrev_b64" => OP_SHIFT_LEFT_LOGICAL,
                                "v_lshrrev_b64" => OP_SHIFT_RIGHT_LOGICAL,
                                _ => OP_SHIFT_RIGHT_ARITHMETIC,
                            };
                            let res64 = b.alloc_id();
                            push_inst(&mut body, op, &[t_u64, res64, v64, sh64]);
                            let r_lo = b.alloc_id();
                            push_inst(&mut body, OP_U_CONVERT, &[t_u32, r_lo, res64]);
                            let c32_64 = b.c_u64(32);
                            let hi64 = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_RIGHT_LOGICAL, &[t_u64, hi64, res64, c32_64]);
                            let r_hi = b.alloc_id();
                            push_inst(&mut body, OP_U_CONVERT, &[t_u32, r_hi, hi64]);
                            if let Some(Operand::Vector { reg, .. }) = v.dst {
                                if let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::V(reg)).map(|w| w.1) {
                                    vals.insert(w, r_lo);
                                }
                                if let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::V(reg + 1)).map(|w| w.1) {
                                    vals.insert(w, r_hi);
                                }
                            }
                            continue;
                        }
                        "v_bfi_b32" => {
                            let n0 = b.alloc_id();
                            push_inst(&mut body, OP_NOT, &[t_u32, n0, s0]);
                            let a = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, a, s0, s1]);
                            let c = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, c, n0, s2]);
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_OR, &[t_u32, id, a, c]);
                            id
                        }
                        "v_cndmask_b32" => {
                            let mask_val = v.src.get(2).and_then(|o| match *o {
                                Operand::Scalar { code, .. } => inst.read(Reg::S(code)),
                                _ => None,
                            });
                            let cond = match mask_val.and_then(|mv| vals.get(&mv).copied()) {
                                Some(id) if mask_val.is_some_and(|mv| bool_vals.contains(&mv)) => id,
                                Some(id) => {
                                    let c = b.alloc_id();
                                    push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, c, id, c_zero]);
                                    c
                                }
                                None => {
                                    let c = b.alloc_id();
                                    push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, c, c_zero, c_zero]);
                                    c
                                }
                            };
                            let id = b.alloc_id();
                            // GFX10 v_cndmask_b32(dst, src0, src1, mask): true -> src1, false -> src0.
                            push_inst(&mut body, OP_SELECT, &[t_u32, id, cond, s1, s0]);
                            id
                        }
                        "v_min_u32" | "v_min_i32" | "v_max_u32" | "v_max_i32" => {
                            let op = match name {
                                "v_min_u32" => GLSL_UMIN,
                                "v_min_i32" => GLSL_SMIN,
                                "v_max_u32" => GLSL_UMAX,
                                _ => GLSL_SMAX,
                            };
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_u32, id, glsl_ext, op, s0, s1]);
                            id
                        }
                        "v_min_f32" | "v_max_f32" => {
                            let (a, c) = (to_f32(&mut b, &mut body, s0), to_f32(&mut b, &mut body, s1));
                            let op = if name == "v_min_f32" { GLSL_FMIN } else { GLSL_FMAX };
                            let f = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_f32, f, glsl_ext, op, a, c]);
                            to_u32(&mut b, &mut body, f)
                        }
                        "v_add_f32" => {
                            let (a, c) = (to_f32(&mut b, &mut body, s0), to_f32(&mut b, &mut body, s1));
                            let f = b.alloc_id();
                            push_inst(&mut body, OP_F_ADD, &[t_f32, f, a, c]);
                            to_u32(&mut b, &mut body, f)
                        }
                        "v_sub_f32" => {
                            let (a, c) = (to_f32(&mut b, &mut body, s0), to_f32(&mut b, &mut body, s1));
                            let f = b.alloc_id();
                            push_inst(&mut body, OP_F_SUB, &[t_f32, f, a, c]);
                            to_u32(&mut b, &mut body, f)
                        }
                        "v_subrev_f32" => {
                            let (a, c) = (to_f32(&mut b, &mut body, s0), to_f32(&mut b, &mut body, s1));
                            let f = b.alloc_id();
                            push_inst(&mut body, OP_F_SUB, &[t_f32, f, c, a]);
                            to_u32(&mut b, &mut body, f)
                        }
                        "v_mul_f32" | "v_mul_legacy_f32" => {
                            let (a, c) = (to_f32(&mut b, &mut body, s0), to_f32(&mut b, &mut body, s1));
                            let f = b.alloc_id();
                            push_inst(&mut body, OP_F_MUL, &[t_f32, f, a, c]);
                            to_u32(&mut b, &mut body, f)
                        }
                        "v_fma_f32" | "v_mad_f32" => {
                            let (a, c, d) = (
                                to_f32(&mut b, &mut body, s0),
                                to_f32(&mut b, &mut body, s1),
                                to_f32(&mut b, &mut body, s2),
                            );
                            let f = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_f32, f, glsl_ext, GLSL_FMA, a, c, d]);
                            to_u32(&mut b, &mut body, f)
                        }
                        "v_add_f16" | "v_sub_f16" | "v_subrev_f16" | "v_mul_f16"
                        | "v_min_f16" | "v_max_f16" | "v_fma_f16" | "v_fmac_f16"
                        | "v_min3_f16" | "v_max3_f16" | "v_rcp_f16" | "v_exp_f16"
                        | "v_log_f16" | "v_sqrt_f16" | "v_rsq_f16" | "v_trunc_f16"
                        | "v_floor_f16" | "v_ceil_f16" | "v_fract_f16" | "v_rndne_f16"
                        | "v_sin_f16" | "v_cos_f16" => {
                            let u0 = b.alloc_id();
                            let u1 = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_v2f32, u0, glsl_ext, GLSL_UNPACK_HALF_2X16, s0]);
                            push_inst(&mut body, OP_EXT_INST, &[t_v2f32, u1, glsl_ext, GLSL_UNPACK_HALF_2X16, s1]);
                            let a = b.alloc_id();
                            let c = b.alloc_id();
                            push_inst(&mut body, OP_COMPOSITE_EXTRACT, &[t_f32, a, u0, 0]);
                            push_inst(&mut body, OP_COMPOSITE_EXTRACT, &[t_f32, c, u1, 0]);
                            let f = b.alloc_id();
                            match name {
                                "v_add_f16" => push_inst(&mut body, OP_F_ADD, &[t_f32, f, a, c]),
                                "v_sub_f16" => push_inst(&mut body, OP_F_SUB, &[t_f32, f, a, c]),
                                "v_subrev_f16" => push_inst(&mut body, OP_F_SUB, &[t_f32, f, c, a]),
                                "v_mul_f16" => push_inst(&mut body, OP_F_MUL, &[t_f32, f, a, c]),
                                "v_min_f16" => push_inst(&mut body, OP_EXT_INST, &[t_f32, f, glsl_ext, GLSL_FMIN, a, c]),
                                "v_max_f16" => push_inst(&mut body, OP_EXT_INST, &[t_f32, f, glsl_ext, GLSL_FMAX, a, c]),
                                "v_rcp_f16" => {
                                    let one = b.c_f32(1.0);
                                    push_inst(&mut body, OP_F_DIV, &[t_f32, f, one, a]);
                                }
                                "v_exp_f16" => push_inst(&mut body, OP_EXT_INST, &[t_f32, f, glsl_ext, GLSL_EXP2, a]),
                                "v_log_f16" => push_inst(&mut body, OP_EXT_INST, &[t_f32, f, glsl_ext, GLSL_LOG2, a]),
                                "v_sqrt_f16" => push_inst(&mut body, OP_EXT_INST, &[t_f32, f, glsl_ext, GLSL_SQRT, a]),
                                "v_rsq_f16" => push_inst(&mut body, OP_EXT_INST, &[t_f32, f, glsl_ext, GLSL_INVERSE_SQRT, a]),
                                "v_trunc_f16" => push_inst(&mut body, OP_EXT_INST, &[t_f32, f, glsl_ext, GLSL_TRUNC, a]),
                                "v_floor_f16" => push_inst(&mut body, OP_EXT_INST, &[t_f32, f, glsl_ext, GLSL_FLOOR, a]),
                                "v_ceil_f16" => push_inst(&mut body, OP_EXT_INST, &[t_f32, f, glsl_ext, GLSL_CEIL, a]),
                                "v_fract_f16" => push_inst(&mut body, OP_EXT_INST, &[t_f32, f, glsl_ext, GLSL_FRACT, a]),
                                "v_rndne_f16" => push_inst(&mut body, OP_EXT_INST, &[t_f32, f, glsl_ext, GLSL_ROUND_EVEN, a]),
                                "v_sin_f16" => push_inst(&mut body, OP_EXT_INST, &[t_f32, f, glsl_ext, GLSL_SIN, a]),
                                "v_cos_f16" => push_inst(&mut body, OP_EXT_INST, &[t_f32, f, glsl_ext, GLSL_COS, a]),
                                "v_min3_f16" | "v_max3_f16" => {
                                    let op = if name == "v_min3_f16" { GLSL_FMIN } else { GLSL_FMAX };
                                    let u2 = b.alloc_id();
                                    push_inst(&mut body, OP_EXT_INST, &[t_v2f32, u2, glsl_ext, GLSL_UNPACK_HALF_2X16, s2]);
                                    let d = b.alloc_id();
                                    push_inst(&mut body, OP_COMPOSITE_EXTRACT, &[t_f32, d, u2, 0]);
                                    let t = b.alloc_id();
                                    push_inst(&mut body, OP_EXT_INST, &[t_f32, t, glsl_ext, op, a, c]);
                                    push_inst(&mut body, OP_EXT_INST, &[t_f32, f, glsl_ext, op, t, d]);
                                }
                                "v_fmac_f16" => {
                                    let old_dst = v
                                        .dst
                                        .and_then(|o| match o {
                                            Operand::Vector { reg, .. } => inst.read(Reg::V(reg)),
                                            _ => None,
                                        })
                                        .and_then(|val| vals.get(&val).copied())
                                        .unwrap_or(c_zero);
                                    let u2 = b.alloc_id();
                                    push_inst(&mut body, OP_EXT_INST, &[t_v2f32, u2, glsl_ext, GLSL_UNPACK_HALF_2X16, old_dst]);
                                    let d = b.alloc_id();
                                    push_inst(&mut body, OP_COMPOSITE_EXTRACT, &[t_f32, d, u2, 0]);
                                    push_inst(&mut body, OP_EXT_INST, &[t_f32, f, glsl_ext, GLSL_FMA, a, c, d]);
                                }
                                _ => {
                                    let u2 = b.alloc_id();
                                    push_inst(&mut body, OP_EXT_INST, &[t_v2f32, u2, glsl_ext, GLSL_UNPACK_HALF_2X16, s2]);
                                    let d = b.alloc_id();
                                    push_inst(&mut body, OP_COMPOSITE_EXTRACT, &[t_f32, d, u2, 0]);
                                    push_inst(&mut body, OP_EXT_INST, &[t_f32, f, glsl_ext, GLSL_FMA, a, c, d]);
                                }
                            }
                            let fz = b.c_f32(0.0);
                            let v2 = b.alloc_id();
                            push_inst(&mut body, OP_COMPOSITE_CONSTRUCT, &[t_v2f32, v2, f, fz]);
                            let pk = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_u32, pk, glsl_ext, GLSL_PACK_HALF_2X16, v2]);
                            pk
                        }
                        "v_pk_add_f16" | "v_pk_mul_f16" | "v_pk_fma_f16" | "v_pk_min_f16" | "v_pk_max_f16" => {
                            let u0 = b.alloc_id();
                            let u1 = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_v2f32, u0, glsl_ext, GLSL_UNPACK_HALF_2X16, s0]);
                            push_inst(&mut body, OP_EXT_INST, &[t_v2f32, u1, glsl_ext, GLSL_UNPACK_HALF_2X16, s1]);
                            let v2 = b.alloc_id();
                            match name {
                                "v_pk_add_f16" => push_inst(&mut body, OP_F_ADD, &[t_v2f32, v2, u0, u1]),
                                "v_pk_mul_f16" => push_inst(&mut body, OP_F_MUL, &[t_v2f32, v2, u0, u1]),
                                "v_pk_min_f16" => push_inst(&mut body, OP_EXT_INST, &[t_v2f32, v2, glsl_ext, GLSL_FMIN, u0, u1]),
                                "v_pk_max_f16" => push_inst(&mut body, OP_EXT_INST, &[t_v2f32, v2, glsl_ext, GLSL_FMAX, u0, u1]),
                                _ => {
                                    let u2 = b.alloc_id();
                                    push_inst(&mut body, OP_EXT_INST, &[t_v2f32, u2, glsl_ext, GLSL_UNPACK_HALF_2X16, s2]);
                                    push_inst(&mut body, OP_EXT_INST, &[t_v2f32, v2, glsl_ext, GLSL_FMA, u0, u1, u2]);
                                }
                            }
                            let pk = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_u32, pk, glsl_ext, GLSL_PACK_HALF_2X16, v2]);
                            pk
                        }
                        "v_fmaak_f32" | "v_fmamk_f32" | "v_mad_legacy_f32"
                        | "v_madak_f32" | "v_madmk_f32" => {
                            let (a, c, d) = (
                                to_f32(&mut b, &mut body, s0),
                                to_f32(&mut b, &mut body, s1),
                                to_f32(&mut b, &mut body, s2),
                            );
                            let (m0, m1, add) = if matches!(name, "v_fmamk_f32" | "v_madmk_f32") {
                                (a, d, c)
                            } else {
                                (a, c, d)
                            };
                            let f = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_f32, f, glsl_ext, GLSL_FMA, m0, m1, add]);
                            to_u32(&mut b, &mut body, f)
                        }
                        "v_cubema_f32" | "v_cubeid_f32" | "v_cubesc_f32" | "v_cubetc_f32" => {
                            let (x, y, z) = (
                                to_f32(&mut b, &mut body, s0),
                                to_f32(&mut b, &mut body, s1),
                                to_f32(&mut b, &mut body, s2),
                            );
                            let ax = b.alloc_id();
                            let ay = b.alloc_id();
                            let az = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_f32, ax, glsl_ext, GLSL_FABS, x]);
                            push_inst(&mut body, OP_EXT_INST, &[t_f32, ay, glsl_ext, GLSL_FABS, y]);
                            push_inst(&mut body, OP_EXT_INST, &[t_f32, az, glsl_ext, GLSL_FABS, z]);
                            let zx = b.alloc_id();
                            let zy = b.alloc_id();
                            let zmaj = b.alloc_id();
                            let ymaj = b.alloc_id();
                            push_inst(&mut body, OP_F_ORD_GREATER_THAN_EQUAL, &[t_bool, zx, az, ax]);
                            push_inst(&mut body, OP_F_ORD_GREATER_THAN_EQUAL, &[t_bool, zy, az, ay]);
                            push_inst(&mut body, OP_LOGICAL_AND, &[t_bool, zmaj, zx, zy]);
                            push_inst(&mut body, OP_F_ORD_GREATER_THAN_EQUAL, &[t_bool, ymaj, ay, ax]);
                            let res = if name == "v_cubema_f32" {
                                let mxy = b.alloc_id();
                                push_inst(&mut body, OP_EXT_INST, &[t_f32, mxy, glsl_ext, GLSL_FMAX, ax, ay]);
                                let m = b.alloc_id();
                                push_inst(&mut body, OP_EXT_INST, &[t_f32, m, glsl_ext, GLSL_FMAX, mxy, az]);
                                let c2 = b.c_f32(2.0);
                                let out = b.alloc_id();
                                push_inst(&mut body, OP_F_MUL, &[t_f32, out, m, c2]);
                                out
                            } else {
                                let fz = b.c_f32(0.0);
                                let neg_f = |b: &mut SpirvBuilder, body: &mut Vec<u32>, v: u32| -> u32 {
                                    let r = b.alloc_id();
                                    push_inst(body, OP_F_ORD_LESS_THAN, &[t_bool, r, v, fz]);
                                    r
                                };
                                let minus_f = |b: &mut SpirvBuilder, body: &mut Vec<u32>, v: u32| -> u32 {
                                    let r = b.alloc_id();
                                    push_inst(body, OP_F_NEGATE, &[t_f32, r, v]);
                                    r
                                };
                                let sel_f = |b: &mut SpirvBuilder, body: &mut Vec<u32>, cond: u32, t_v: u32, f_v: u32| -> u32 {
                                    let r = b.alloc_id();
                                    push_inst(body, OP_SELECT, &[t_f32, r, cond, t_v, f_v]);
                                    r
                                };
                                let (zv, yv, xv) = match name {
                                    "v_cubeid_f32" => {
                                        let (nz, ny, nx) = (neg_f(&mut b, &mut body, z), neg_f(&mut b, &mut body, y), neg_f(&mut b, &mut body, x));
                                        let (f0, f1, f2, f3, f4, f5) = (b.c_f32(0.0), b.c_f32(1.0), b.c_f32(2.0), b.c_f32(3.0), b.c_f32(4.0), b.c_f32(5.0));
                                        (sel_f(&mut b, &mut body, nz, f5, f4), sel_f(&mut b, &mut body, ny, f3, f2), sel_f(&mut b, &mut body, nx, f1, f0))
                                    }
                                    "v_cubesc_f32" => {
                                        let (nz, nx) = (neg_f(&mut b, &mut body, z), neg_f(&mut b, &mut body, x));
                                        let (mx, mz) = (minus_f(&mut b, &mut body, x), minus_f(&mut b, &mut body, z));
                                        (sel_f(&mut b, &mut body, nz, mx, x), x, sel_f(&mut b, &mut body, nx, z, mz))
                                    }
                                    _ => {
                                        let ny = neg_f(&mut b, &mut body, y);
                                        let (my, mz) = (minus_f(&mut b, &mut body, y), minus_f(&mut b, &mut body, z));
                                        (my, sel_f(&mut b, &mut body, ny, mz, z), my)
                                    }
                                };
                                let t = sel_f(&mut b, &mut body, ymaj, yv, xv);
                                sel_f(&mut b, &mut body, zmaj, zv, t)
                            };
                            to_u32(&mut b, &mut body, res)
                        }
                        "v_xnor_b32" => {
                            let xr = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_XOR, &[t_u32, xr, s0, s1]);
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_NOT, &[t_u32, id, xr]);
                            id
                        }
                        "v_bfm_b32" => {
                            let c31 = b.c_u32(31);
                            let w = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, w, s0, c31]);
                            let o = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, o, s1, c31]);
                            let sh = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, sh, c_one, w]);
                            let m = b.alloc_id();
                            push_inst(&mut body, OP_I_SUB, &[t_u32, m, sh, c_one]);
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, id, m, o]);
                            id
                        }
                        "v_cvt_pk_u8_f32" => {
                            let f = to_f32(&mut b, &mut body, s0);
                            let rnd = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_f32, rnd, glsl_ext, GLSL_ROUND_EVEN, f]);
                            let fz = b.c_f32(0.0);
                            let f255 = b.c_f32(255.0);
                            let cl0 = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_f32, cl0, glsl_ext, GLSL_FMAX, rnd, fz]);
                            let cl = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_f32, cl, glsl_ext, GLSL_FMIN, cl0, f255]);
                            let byte = b.alloc_id();
                            push_inst(&mut body, OP_CONVERT_F_TO_U, &[t_u32, byte, cl]);
                            let c3 = b.c_u32(3);
                            let c8 = b.c_u32(8);
                            let cff = b.c_u32(0xff);
                            let bidx = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, bidx, s1, c3]);
                            let sh = b.alloc_id();
                            push_inst(&mut body, OP_I_MUL, &[t_u32, sh, bidx, c8]);
                            let mask = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, mask, cff, sh]);
                            let inv_mask = b.alloc_id();
                            push_inst(&mut body, OP_NOT, &[t_u32, inv_mask, mask]);
                            let cleared = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, cleared, s2, inv_mask]);
                            let placed = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, placed, byte, sh]);
                            let out = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_OR, &[t_u32, out, cleared, placed]);
                            out
                        }
                        "v_writelane_b32" => {
                            let lane = b.alloc_id();
                            push_inst(&mut body, OP_LOAD, &[t_u32, lane, v_lane_var]);
                            let c63 = b.c_u32(63);
                            let target_lane = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, target_lane, s1, c63]);
                            let is_hit = b.alloc_id();
                            push_inst(&mut body, OP_I_EQUAL, &[t_bool, is_hit, lane, target_lane]);
                            let dst_old = v
                                .dst
                                .and_then(|d| match d {
                                    Operand::Vector { reg, .. } => inst.read(Reg::V(reg)).and_then(|v| vals.get(&v).copied()),
                                    _ => None,
                                })
                                .unwrap_or(c_zero);
                            let out = b.alloc_id();
                            push_inst(&mut body, OP_SELECT, &[t_u32, out, is_hit, s0, dst_old]);
                            out
                        }
                        "v_bfrev_b32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_BIT_REVERSE, &[t_u32, id, s0]);
                            id
                        }
                        "v_xad_u32" => {
                            let x = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_XOR, &[t_u32, x, s0, s1]);
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_I_ADD, &[t_u32, id, x, s2]);
                            id
                        }
                        "v_med3_i32" => {
                            let (a, c, d) = (
                                to_i32(&mut b, &mut body, s0),
                                to_i32(&mut b, &mut body, s1),
                                to_i32(&mut b, &mut body, s2),
                            );
                            let mn = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_i32, mn, glsl_ext, GLSL_SMIN, a, c]);
                            let mx = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_i32, mx, glsl_ext, GLSL_SMAX, a, c]);
                            let mn2 = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_i32, mn2, glsl_ext, GLSL_SMIN, mx, d]);
                            let med = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_i32, med, glsl_ext, GLSL_SMAX, mn, mn2]);
                            to_u32(&mut b, &mut body, med)
                        }
                        "v_med3_u32" => {
                            let mn = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_u32, mn, glsl_ext, GLSL_UMIN, s0, s1]);
                            let mx = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_u32, mx, glsl_ext, GLSL_UMAX, s0, s1]);
                            let mn2 = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_u32, mn2, glsl_ext, GLSL_UMIN, mx, s2]);
                            let med = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_u32, med, glsl_ext, GLSL_UMAX, mn, mn2]);
                            med
                        }
                        "v_permlanex16_b32" => {
                            let c_sub = b.c_u32(SCOPE_SUBGROUP);
                            let lane = b.alloc_id();
                            push_inst(&mut body, OP_LOAD, &[t_u32, lane, v_lane_var]);
                            let c_not31 = b.c_u32(!31u32);
                            let c16 = b.c_u32(16);
                            let c8 = b.c_u32(8);
                            let c7 = b.c_u32(7);
                            let c4 = b.c_u32(4);
                            let c15 = b.c_u32(15);
                            let row_hi = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, row_hi, lane, c_not31]);
                            let h_bit = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, h_bit, lane, c16]);
                            let h_flip = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_XOR, &[t_u32, h_flip, h_bit, c16]);
                            let half_base = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_OR, &[t_u32, half_base, row_hi, h_flip]);
                            let hi_half_b = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, hi_half_b, lane, c8]);
                            let use_s2 = b.alloc_id();
                            push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, use_s2, hi_half_b, c_zero]);
                            let sel_word = b.alloc_id();
                            push_inst(&mut body, OP_SELECT, &[t_u32, sel_word, use_s2, s2, s1]);
                            let nib_idx = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, nib_idx, lane, c7]);
                            let shift = b.alloc_id();
                            push_inst(&mut body, OP_I_MUL, &[t_u32, shift, nib_idx, c4]);
                            let shifted = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_RIGHT_LOGICAL, &[t_u32, shifted, sel_word, shift]);
                            let nibble = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, nibble, shifted, c15]);
                            let src_lane = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_OR, &[t_u32, src_lane, half_base, nibble]);
                            let out = b.alloc_id();
                            push_inst(&mut body, OP_GROUP_NON_UNIFORM_SHUFFLE, &[t_u32, out, c_sub, s0, src_lane]);
                            out
                        }
                        "v_perm_b32" => {
                            let c3 = b.c_u32(3);
                            let c4 = b.c_u32(4);
                            let c12 = b.c_u32(12);
                            let cff = b.c_u32(0xff);
                            let mut acc = c_zero;
                            for bi in 0..4u32 {
                                let sh = b.c_u32(bi * 8);
                                let sel_sh = b.alloc_id();
                                push_inst(&mut body, OP_SHIFT_RIGHT_LOGICAL, &[t_u32, sel_sh, s2, sh]);
                                let sel = b.alloc_id();
                                push_inst(&mut body, OP_BITWISE_AND, &[t_u32, sel, sel_sh, cff]);
                                let hi_b = b.alloc_id();
                                push_inst(&mut body, OP_BITWISE_AND, &[t_u32, hi_b, sel, c4]);
                                let is_hi = b.alloc_id();
                                push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, is_hi, hi_b, c_zero]);
                                let word = b.alloc_id();
                                push_inst(&mut body, OP_SELECT, &[t_u32, word, is_hi, s0, s1]);
                                let bidx = b.alloc_id();
                                push_inst(&mut body, OP_BITWISE_AND, &[t_u32, bidx, sel, c3]);
                                let bsh = b.alloc_id();
                                push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, bsh, bidx, c3]);
                                let wsh = b.alloc_id();
                                push_inst(&mut body, OP_SHIFT_RIGHT_LOGICAL, &[t_u32, wsh, word, bsh]);
                                let mut byte = b.alloc_id();
                                push_inst(&mut body, OP_BITWISE_AND, &[t_u32, byte, wsh, cff]);
                                let is12 = b.alloc_id();
                                push_inst(&mut body, OP_I_EQUAL, &[t_bool, is12, sel, c12]);
                                let b12 = b.alloc_id();
                                push_inst(&mut body, OP_SELECT, &[t_u32, b12, is12, c_zero, byte]);
                                byte = b12;
                                let is_hi12 = b.alloc_id();
                                push_inst(&mut body, OP_U_GREATER_THAN, &[t_bool, is_hi12, sel, c12]);
                                let b_hi = b.alloc_id();
                                push_inst(&mut body, OP_SELECT, &[t_u32, b_hi, is_hi12, cff, byte]);
                                byte = b_hi;
                                let placed = if bi == 0 {
                                    byte
                                } else {
                                    let id = b.alloc_id();
                                    push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, id, byte, sh]);
                                    id
                                };
                                let next_acc = b.alloc_id();
                                push_inst(&mut body, OP_BITWISE_OR, &[t_u32, next_acc, acc, placed]);
                                acc = next_acc;
                            }
                            acc
                        }
                        "v_cvt_f32_ubyte0" | "v_cvt_f32_ubyte1" | "v_cvt_f32_ubyte2" | "v_cvt_f32_ubyte3" => {
                            let shift = match name {
                                "v_cvt_f32_ubyte1" => 8,
                                "v_cvt_f32_ubyte2" => 16,
                                "v_cvt_f32_ubyte3" => 24,
                                _ => 0,
                            };
                            let shifted = if shift == 0 {
                                s0
                            } else {
                                let sh = b.c_u32(shift);
                                let id = b.alloc_id();
                                push_inst(&mut body, OP_SHIFT_RIGHT_LOGICAL, &[t_u32, id, s0, sh]);
                                id
                            };
                            let mask = b.c_u32(0xff);
                            let byte = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, byte, shifted, mask]);
                            let f = b.alloc_id();
                            push_inst(&mut body, OP_CONVERT_U_TO_F, &[t_f32, f, byte]);
                            to_u32(&mut b, &mut body, f)
                        }
                        "v_fma_mix_f32" | "v_fma_mixlo_f16" | "v_fma_mixhi_f16" => {
                            let mut args = [0u32; 3];
                            let raw = [s0, s1, s2];
                            for i in 0..3 {
                                let mut f = if (v.opsel_hi >> i) & 1 != 0 {
                                    let vec2 = b.alloc_id();
                                    push_inst(&mut body, OP_EXT_INST, &[t_v2f32, vec2, glsl_ext, GLSL_UNPACK_HALF_2X16, raw[i]]);
                                    let comp = u32::from((v.opsel >> i) & 1);
                                    let ex = b.alloc_id();
                                    push_inst(&mut body, OP_COMPOSITE_EXTRACT, &[t_f32, ex, vec2, comp]);
                                    ex
                                } else {
                                    to_f32(&mut b, &mut body, raw[i])
                                };
                                if (v.neg_hi >> i) & 1 != 0 {
                                    let af = b.alloc_id();
                                    push_inst(&mut body, OP_EXT_INST, &[t_f32, af, glsl_ext, GLSL_FABS, f]);
                                    f = af;
                                }
                                if (v.neg >> i) & 1 != 0 {
                                    let nf = b.alloc_id();
                                    push_inst(&mut body, OP_F_NEGATE, &[t_f32, nf, f]);
                                    f = nf;
                                }
                                args[i] = f;
                            }
                            let f = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_f32, f, glsl_ext, GLSL_FMA, args[0], args[1], args[2]]);
                            if name == "v_fma_mix_f32" {
                                to_u32(&mut b, &mut body, f)
                            } else {
                                let fzero = b.c_f32(0.0);
                                let vec2 = b.alloc_id();
                                push_inst(&mut body, OP_COMPOSITE_CONSTRUCT, &[t_v2f32, vec2, f, fzero]);
                                let pk = b.alloc_id();
                                push_inst(&mut body, OP_EXT_INST, &[t_u32, pk, glsl_ext, GLSL_PACK_HALF_2X16, vec2]);
                                if name == "v_fma_mixhi_f16" {
                                    let c16 = b.c_u32(16);
                                    let sh = b.alloc_id();
                                    push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, sh, pk, c16]);
                                    sh
                                } else {
                                    pk
                                }
                            }
                        }
                        "v_cvt_f32_f16" => {
                            let vec2 = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_v2f32, vec2, glsl_ext, GLSL_UNPACK_HALF_2X16, s0]);
                            let f = b.alloc_id();
                            push_inst(&mut body, OP_COMPOSITE_EXTRACT, &[t_f32, f, vec2, 0]);
                            to_u32(&mut b, &mut body, f)
                        }
                        "v_cvt_f16_f32" => {
                            let a = to_f32(&mut b, &mut body, s0);
                            let fzero = b.c_f32(0.0);
                            let vec2 = b.alloc_id();
                            push_inst(&mut body, OP_COMPOSITE_CONSTRUCT, &[t_v2f32, vec2, a, fzero]);
                            let pk = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_u32, pk, glsl_ext, GLSL_PACK_HALF_2X16, vec2]);
                            pk
                        }
                        "v_cvt_pkrtz_f16_f32" => {
                            let (a, c) = (to_f32(&mut b, &mut body, s0), to_f32(&mut b, &mut body, s1));
                            let vec2 = b.alloc_id();
                            push_inst(&mut body, OP_COMPOSITE_CONSTRUCT, &[t_v2f32, vec2, a, c]);
                            let pk = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_u32, pk, glsl_ext, GLSL_PACK_HALF_2X16, vec2]);
                            pk
                        }
                        "v_pack_b32_f16" => {
                            // Two f16 sources (NOT f32): apply abs/neg/opsel per
                            // 16-bit half, then pack h0 | (h1 << 16).
                            let mut halves = [0u32; 2];
                            for k in 0..2u32 {
                                let mut h = if k == 0 { s0 } else { s1 };
                                if (v.opsel >> k) & 1 != 0 {
                                    let sh = b.c_u32(16);
                                    let t = b.alloc_id();
                                    push_inst(&mut body, OP_SHIFT_RIGHT_LOGICAL, &[t_u32, t, h, sh]);
                                    h = t;
                                }
                                let mask = b.c_u32(if (v.abs >> k) & 1 != 0 { 0x7fff } else { 0xffff });
                                let m = b.alloc_id();
                                push_inst(&mut body, OP_BITWISE_AND, &[t_u32, m, h, mask]);
                                h = m;
                                if (v.neg >> k) & 1 != 0 {
                                    let x = b.c_u32(0x8000);
                                    let t = b.alloc_id();
                                    push_inst(&mut body, OP_BITWISE_XOR, &[t_u32, t, h, x]);
                                    h = t;
                                }
                                halves[k as usize] = h;
                            }
                            let sh16 = b.c_u32(16);
                            let hi = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, hi, halves[1], sh16]);
                            let pk = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_OR, &[t_u32, pk, halves[0], hi]);
                            pk
                        }
                        "v_add_nc_u16" | "v_sub_nc_u16" | "v_mul_lo_u16" | "v_lshlrev_b16" | "v_lshrrev_b16" => {
                            let mask16 = b.c_u32(0xffff);
                            let a = b.alloc_id();
                            let c = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, a, s0, mask16]);
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, c, s1, mask16]);
                            let op = match name {
                                "v_add_nc_u16" => OP_I_ADD,
                                "v_sub_nc_u16" => OP_I_SUB,
                                "v_mul_lo_u16" => OP_I_MUL,
                                "v_lshlrev_b16" => OP_SHIFT_LEFT_LOGICAL,
                                _ => OP_SHIFT_RIGHT_LOGICAL,
                            };
                            let (lhs, rhs) = if name.contains("rev") { (c, a) } else { (a, c) };
                            let raw = b.alloc_id();
                            push_inst(&mut body, op, &[t_u32, raw, lhs, rhs]);
                            let masked = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, masked, raw, mask16]);
                            masked
                        }
                        "v_fmac_f32" | "v_mac_f32" => {
                            let dst_old = v
                                .dst
                                .and_then(|d| match d {
                                    Operand::Vector { reg, .. } => inst.read(Reg::V(reg)).and_then(|v| vals.get(&v).copied()),
                                    _ => None,
                                })
                                .unwrap_or(c_zero);
                            let (a, c, d) = (
                                to_f32(&mut b, &mut body, s0),
                                to_f32(&mut b, &mut body, s1),
                                to_f32(&mut b, &mut body, dst_old),
                            );
                            let f = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_f32, f, glsl_ext, GLSL_FMA, a, c, d]);
                            to_u32(&mut b, &mut body, f)
                        }
                        "v_mul_u32_u24" | "v_mad_u32_u24" => {
                            let mask24 = b.c_u32(0x00ff_ffff);
                            let a = b.alloc_id();
                            let c = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, a, s0, mask24]);
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, c, s1, mask24]);
                            let p = b.alloc_id();
                            push_inst(&mut body, OP_I_MUL, &[t_u32, p, a, c]);
                            if name == "v_mad_u32_u24" {
                                let sum = b.alloc_id();
                                push_inst(&mut body, OP_I_ADD, &[t_u32, sum, p, s2]);
                                sum
                            } else {
                                p
                            }
                        }
                        "v_mul_i32_i24" | "v_mad_i32_i24" => {
                            let c0 = b.c_u32(0);
                            let c24 = b.c_u32(24);
                            let sa = to_i32(&mut b, &mut body, s0);
                            let sc = to_i32(&mut b, &mut body, s1);
                            let a = b.alloc_id();
                            let c = b.alloc_id();
                            push_inst(&mut body, OP_BIT_FIELD_S_EXTRACT, &[t_i32, a, sa, c0, c24]);
                            push_inst(&mut body, OP_BIT_FIELD_S_EXTRACT, &[t_i32, c, sc, c0, c24]);
                            let p = b.alloc_id();
                            push_inst(&mut body, OP_I_MUL, &[t_i32, p, a, c]);
                            let pu = to_u32(&mut b, &mut body, p);
                            if name == "v_mad_i32_i24" {
                                let sum = b.alloc_id();
                                push_inst(&mut body, OP_I_ADD, &[t_u32, sum, pu, s2]);
                                sum
                            } else {
                                pu
                            }
                        }
                        "v_mul_hi_u32" => {
                            let pair = b.alloc_id();
                            push_inst(&mut body, OP_U_MUL_EXTENDED, &[t_struct_u32x2, pair, s0, s1]);
                            let hi = b.alloc_id();
                            push_inst(&mut body, OP_COMPOSITE_EXTRACT, &[t_u32, hi, pair, 1]);
                            hi
                        }
                        "v_mul_hi_i32" => {
                            let a = to_i32(&mut b, &mut body, s0);
                            let c = to_i32(&mut b, &mut body, s1);
                            let pair = b.alloc_id();
                            push_inst(&mut body, OP_S_MUL_EXTENDED, &[t_struct_i32x2, pair, a, c]);
                            let hi = b.alloc_id();
                            push_inst(&mut body, OP_COMPOSITE_EXTRACT, &[t_i32, hi, pair, 1]);
                            to_u32(&mut b, &mut body, hi)
                        }
                        "v_lshl_add_u32" => {
                            let sl = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, sl, s0, s1]);
                            let sum = b.alloc_id();
                            push_inst(&mut body, OP_I_ADD, &[t_u32, sum, sl, s2]);
                            sum
                        }
                        "v_add_lshl_u32" => {
                            let sum = b.alloc_id();
                            push_inst(&mut body, OP_I_ADD, &[t_u32, sum, s0, s1]);
                            let sl = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, sl, sum, s2]);
                            sl
                        }
                        "v_lshl_or_b32" => {
                            let sl = b.alloc_id();
                            push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, sl, s0, s1]);
                            let or = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_OR, &[t_u32, or, sl, s2]);
                            or
                        }
                        "v_and_or_b32" => {
                            let and = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, and, s0, s1]);
                            let or = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_OR, &[t_u32, or, and, s2]);
                            or
                        }
                        "v_or3_b32" => {
                            let t = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_OR, &[t_u32, t, s0, s1]);
                            let or = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_OR, &[t_u32, or, t, s2]);
                            or
                        }
                        "v_add3_u32" => {
                            let t = b.alloc_id();
                            push_inst(&mut body, OP_I_ADD, &[t_u32, t, s0, s1]);
                            let sum = b.alloc_id();
                            push_inst(&mut body, OP_I_ADD, &[t_u32, sum, t, s2]);
                            sum
                        }
                        "v_readfirstlane_b32" | "v_readlane_b32" => {
                            let c_sub = b.c_u32(SCOPE_SUBGROUP);
                            let id = b.alloc_id();
                            if name == "v_readfirstlane_b32" {
                                push_inst(&mut body, OP_GROUP_NON_UNIFORM_BROADCAST_FIRST, &[t_u32, id, c_sub, s0]);
                            } else {
                                let c63 = b.c_u32(63);
                                let lane = b.alloc_id();
                                push_inst(&mut body, OP_BITWISE_AND, &[t_u32, lane, s1, c63]);
                                push_inst(&mut body, OP_GROUP_NON_UNIFORM_SHUFFLE, &[t_u32, id, c_sub, s0, lane]);
                            }
                            if let Some(Operand::Scalar { code, .. }) = v.dst
                                && let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::S(code)).map(|w| w.1)
                            {
                                vals.insert(w, id);
                            }
                            continue;
                        }
                        "v_mbcnt_lo_u32_b32" | "v_mbcnt_hi_u32_b32" => {
                            let lane = b.alloc_id();
                            push_inst(&mut body, OP_LOAD, &[t_u32, lane, v_lane_var]);
                            let c32 = b.c_u32(32);
                            let c_all = b.c_u32(u32::MAX);
                            let masked = if name == "v_mbcnt_lo_u32_b32" {
                                let lt = b.alloc_id();
                                push_inst(&mut body, OP_U_LESS_THAN, &[t_bool, lt, lane, c32]);
                                let sh = b.alloc_id();
                                push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, sh, c_one, lane]);
                                let m = b.alloc_id();
                                push_inst(&mut body, OP_I_SUB, &[t_u32, m, sh, c_one]);
                                let sel = b.alloc_id();
                                push_inst(&mut body, OP_SELECT, &[t_u32, sel, lt, m, c_all]);
                                let a = b.alloc_id();
                                push_inst(&mut body, OP_BITWISE_AND, &[t_u32, a, s0, sel]);
                                a
                            } else {
                                let ge = b.alloc_id();
                                push_inst(&mut body, OP_U_GREATER_THAN_EQUAL, &[t_bool, ge, lane, c32]);
                                let lhi = b.alloc_id();
                                push_inst(&mut body, OP_I_SUB, &[t_u32, lhi, lane, c32]);
                                let sh = b.alloc_id();
                                push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, sh, c_one, lhi]);
                                let m = b.alloc_id();
                                push_inst(&mut body, OP_I_SUB, &[t_u32, m, sh, c_one]);
                                let sel = b.alloc_id();
                                push_inst(&mut body, OP_SELECT, &[t_u32, sel, ge, m, c_zero]);
                                let a = b.alloc_id();
                                push_inst(&mut body, OP_BITWISE_AND, &[t_u32, a, s0, sel]);
                                a
                            };
                            let cnt = b.alloc_id();
                            push_inst(&mut body, OP_BIT_COUNT, &[t_u32, cnt, masked]);
                            let sum = b.alloc_id();
                            push_inst(&mut body, OP_I_ADD, &[t_u32, sum, cnt, s1]);
                            sum
                        }
                        "v_sqrt_f32" | "v_rsq_f32" | "v_floor_f32" | "v_fract_f32"
                        | "v_log_f32" | "v_exp_f32" | "v_sin_f32" | "v_cos_f32"
                        | "v_rndne_f32" | "v_trunc_f32" | "v_ceil_f32" => {
                            let a = to_f32(&mut b, &mut body, s0);
                            let op = match name {
                                "v_sqrt_f32" => GLSL_SQRT,
                                "v_rsq_f32" => GLSL_INVERSE_SQRT,
                                "v_floor_f32" => GLSL_FLOOR,
                                "v_fract_f32" => GLSL_FRACT,
                                "v_log_f32" => GLSL_LOG2,
                                "v_exp_f32" => GLSL_EXP2,
                                "v_sin_f32" => GLSL_SIN,
                                "v_cos_f32" => GLSL_COS,
                                "v_rndne_f32" => GLSL_ROUND_EVEN,
                                "v_trunc_f32" => GLSL_TRUNC,
                                _ => GLSL_CEIL,
                            };
                            let f = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_f32, f, glsl_ext, op, a]);
                            to_u32(&mut b, &mut body, f)
                        }
                        "v_rcp_f32" | "v_rcp_iflag_f32" => {
                            let a = to_f32(&mut b, &mut body, s0);
                            let one = b.c_f32(1.0);
                            let f = b.alloc_id();
                            push_inst(&mut body, OP_F_DIV, &[t_f32, f, one, a]);
                            to_u32(&mut b, &mut body, f)
                        }
                        "v_cvt_f32_u32" => {
                            let f = b.alloc_id();
                            push_inst(&mut body, OP_CONVERT_U_TO_F, &[t_f32, f, s0]);
                            to_u32(&mut b, &mut body, f)
                        }
                        "v_cvt_f32_i32" => {
                            let si = to_i32(&mut b, &mut body, s0);
                            let f = b.alloc_id();
                            push_inst(&mut body, OP_CONVERT_S_TO_F, &[t_f32, f, si]);
                            to_u32(&mut b, &mut body, f)
                        }
                        "v_cvt_u32_f32" => {
                            let a = to_f32(&mut b, &mut body, s0);
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_CONVERT_F_TO_U, &[t_u32, id, a]);
                            id
                        }
                        "v_cvt_i32_f32" => {
                            let a = to_f32(&mut b, &mut body, s0);
                            let si = b.alloc_id();
                            push_inst(&mut body, OP_CONVERT_F_TO_S, &[t_i32, si, a]);
                            to_u32(&mut b, &mut body, si)
                        }
                        _ => {
                            return Err(ShaderError::Unsupported {
                                offset: inst.machine.offset,
                                what: name,
                            });
                        }
                    };
                    if let Some(Operand::Vector { reg, .. }) = v.dst
                        && let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::V(reg)).map(|w| w.1)
                    {
                        vals.insert(w, res);
                    }
                }
                Fields::Buffer { data, addr, rsrc, soffset, offset, offen, idxen, .. } => {
                    let w0 = read_op(&mut b, &vals, inst, *rsrc, 0);
                    let w1 = read_op(&mut b, &vals, inst, *rsrc, 1);
                    let mask16 = b.c_u32(0xffff);
                    let hi = b.alloc_id();
                    push_inst(&mut body, OP_BITWISE_AND, &[t_u32, hi, w1, mask16]);
                    let mut full_addr = make_u64(&mut b, &mut body, w0, hi);
                    let mut byte_off = c_zero;
                    if *idxen && *offen {
                        let c16 = b.c_u32(16);
                        let c3fff = b.c_u32(0x3fff);
                        let sh = b.alloc_id();
                        push_inst(&mut body, OP_SHIFT_RIGHT_LOGICAL, &[t_u32, sh, w1, c16]);
                        let stride = b.alloc_id();
                        push_inst(&mut body, OP_BITWISE_AND, &[t_u32, stride, sh, c3fff]);
                        // A zero stride (inline CBV/vec4 with w1 == 0) would
                        // collapse every index to offset 0; fall back to 16.
                        let nz = b.alloc_id();
                        push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, nz, stride, c_zero]);
                        let eff = b.alloc_id();
                        push_inst(&mut body, OP_SELECT, &[t_u32, eff, nz, stride, c16]);
                        let idx = read_op(&mut b, &vals, inst, *addr, 0);
                        let voff = read_op(&mut b, &vals, inst, *addr, 1);
                        let mul = b.alloc_id();
                        push_inst(&mut body, OP_I_MUL, &[t_u32, mul, idx, eff]);
                        let sum = b.alloc_id();
                        push_inst(&mut body, OP_I_ADD, &[t_u32, sum, mul, voff]);
                        byte_off = sum;
                    } else if *idxen {
                        let c16 = b.c_u32(16);
                        let c3fff = b.c_u32(0x3fff);
                        let sh = b.alloc_id();
                        push_inst(&mut body, OP_SHIFT_RIGHT_LOGICAL, &[t_u32, sh, w1, c16]);
                        let stride = b.alloc_id();
                        push_inst(&mut body, OP_BITWISE_AND, &[t_u32, stride, sh, c3fff]);
                        let nz = b.alloc_id();
                        push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, nz, stride, c_zero]);
                        let eff = b.alloc_id();
                        push_inst(&mut body, OP_SELECT, &[t_u32, eff, nz, stride, c16]);
                        let idx = read_op(&mut b, &vals, inst, *addr, 0);
                        let mul = b.alloc_id();
                        push_inst(&mut body, OP_I_MUL, &[t_u32, mul, idx, eff]);
                        byte_off = mul;
                    } else if *offen {
                        byte_off = read_op(&mut b, &vals, inst, *addr, 0);
                    }
                    if byte_off != c_zero {
                        let off64 = b.alloc_id();
                        push_inst(&mut body, OP_U_CONVERT, &[t_u64, off64, byte_off]);
                        let sum = b.alloc_id();
                        push_inst(&mut body, OP_I_ADD, &[t_u64, sum, full_addr, off64]);
                        full_addr = sum;
                    }
                    let soff = read_op(&mut b, &vals, inst, *soffset, 0);
                    if soff != c_zero {
                        let soff64 = b.alloc_id();
                        push_inst(&mut body, OP_U_CONVERT, &[t_u64, soff64, soff]);
                        let sum = b.alloc_id();
                        push_inst(&mut body, OP_I_ADD, &[t_u64, sum, full_addr, soff64]);
                        full_addr = sum;
                    }
                    if *offset != 0 {
                        let c_off = b.c_u64(u64::from(*offset));
                        let sum = b.alloc_id();
                        push_inst(&mut body, OP_I_ADD, &[t_u64, sum, full_addr, c_off]);
                        full_addr = sum;
                    }
                    if name.starts_with("buffer_atomic_") {
                        let (phys, safe) = resolve_bda(&mut b, &mut body, full_addr);
                        let store_phys = b.alloc_id();
                        push_inst(&mut body, OP_SELECT, &[t_u64, store_phys, safe, phys, bda_sink_store_u64]);
                        let ptr = b.alloc_id();
                        push_inst(&mut body, OP_CONVERT_U_TO_PTR, &[t_ptr_bda_u32, ptr, store_phys]);
                        let old = if name == "buffer_atomic_cmpswap" {
                            let val = data.map(|d| read_op(&mut b, &vals, inst, d, 0)).unwrap_or(c_zero);
                            let cmp = data.map(|d| read_op(&mut b, &vals, inst, d, 1)).unwrap_or(c_zero);
                            let res = b.alloc_id();
                            push_inst(
                                &mut body,
                                OP_ATOMIC_COMPARE_EXCHANGE,
                                &[t_u32, res, ptr, c_scope_dev, c_sem_none, c_sem_none, val, cmp],
                            );
                            res
                        } else {
                            let atomic_op = match name {
                                "buffer_atomic_add" => OP_ATOMIC_I_ADD,
                                "buffer_atomic_swap" => OP_ATOMIC_EXCHANGE,
                                "buffer_atomic_umin" => OP_ATOMIC_U_MIN,
                                "buffer_atomic_umax" => OP_ATOMIC_U_MAX,
                                "buffer_atomic_smin" => OP_ATOMIC_S_MIN,
                                "buffer_atomic_smax" => OP_ATOMIC_S_MAX,
                                "buffer_atomic_and" => OP_ATOMIC_AND,
                                "buffer_atomic_or" => OP_ATOMIC_OR,
                                "buffer_atomic_xor" => OP_ATOMIC_XOR,
                                _ => {
                                    return Err(ShaderError::Unsupported {
                                        offset: inst.machine.offset,
                                        what: name,
                                    });
                                }
                            };
                            let val = data.map(|d| read_op(&mut b, &vals, inst, d, 0)).unwrap_or(c_zero);
                            let res = b.alloc_id();
                            push_inst(&mut body, atomic_op, &[t_u32, res, ptr, c_scope_dev, c_sem_none, val]);
                            res
                        };
                        if let Some(Operand::Vector { reg, .. }) = *data
                            && let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::V(reg)).map(|w| w.1)
                        {
                            vals.insert(w, old);
                        }
                        continue;
                    }
                    if matches!(name, "buffer_load_ubyte" | "buffer_load_sbyte" | "buffer_load_ushort" | "buffer_load_sshort") {
                        let mask_align = b.c_u64(!3u64);
                        let aligned_addr = b.alloc_id();
                        push_inst(&mut body, OP_BITWISE_AND, &[t_u64, aligned_addr, full_addr, mask_align]);
                        let word = bda_load_u32(&mut b, &mut body, aligned_addr);
                        let c3_64 = b.c_u64(3);
                        let byte_off64 = b.alloc_id();
                        push_inst(&mut body, OP_BITWISE_AND, &[t_u64, byte_off64, full_addr, c3_64]);
                        let byte_off_u = b.alloc_id();
                        push_inst(&mut body, OP_U_CONVERT, &[t_u32, byte_off_u, byte_off64]);
                        let c3 = b.c_u32(3);
                        let bit_off = b.alloc_id();
                        push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, bit_off, byte_off_u, c3]);
                        let bits = if name.contains("byte") { b.c_u32(8) } else { b.c_u32(16) };
                        let val = if name.contains("_sbyte") || name.contains("_sshort") {
                            let wi = to_i32(&mut b, &mut body, word);
                            let ex = b.alloc_id();
                            push_inst(&mut body, OP_BIT_FIELD_S_EXTRACT, &[t_i32, ex, wi, bit_off, bits]);
                            to_u32(&mut b, &mut body, ex)
                        } else {
                            let ex = b.alloc_id();
                            push_inst(&mut body, OP_BIT_FIELD_U_EXTRACT, &[t_u32, ex, word, bit_off, bits]);
                            ex
                        };
                        if let Some(Operand::Vector { reg, .. }) = *data
                            && let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::V(reg)).map(|w| w.1)
                        {
                            vals.insert(w, val);
                        }
                        continue;
                    }
                    let dwords: u8 = match name {
                        "buffer_load_dword" | "buffer_store_dword" | "buffer_store_short" | "buffer_store_short_d16_hi" | "buffer_store_byte" | "buffer_load_format_x" | "buffer_store_format_x" | "tbuffer_load_format_x" | "tbuffer_store_format_x" | "buffer_load_format_d16_x" | "buffer_load_format_d16_xy" | "buffer_store_format_d16_x" | "buffer_store_format_d16_xy" => 1,
                        "buffer_load_dwordx2" | "buffer_store_dwordx2" | "buffer_load_format_xy" | "buffer_store_format_xy" | "tbuffer_load_format_xy" | "tbuffer_store_format_xy" | "buffer_load_format_d16_xyz" | "buffer_load_format_d16_xyzw" | "buffer_store_format_d16_xyz" | "buffer_store_format_d16_xyzw" => 2,
                        "buffer_load_dwordx3" | "buffer_store_dwordx3" | "buffer_load_format_xyz" | "buffer_store_format_xyz" | "tbuffer_load_format_xyz" | "tbuffer_store_format_xyz" => 3,
                        "buffer_load_dwordx4" | "buffer_store_dwordx4" | "buffer_load_format_xyzw" | "buffer_store_format_xyzw" | "tbuffer_load_format_xyzw" | "tbuffer_store_format_xyzw" => 4,
                        _ => {
                            return Err(ShaderError::Unsupported {
                                offset: inst.machine.offset,
                                what: name,
                            });
                        }
                    };
                    if name.contains("_load_") {
                        if let Some(Operand::Vector { reg, .. }) = *data {
                            for k in 0..dwords {
                                let elem_addr = if k == 0 {
                                    full_addr
                                } else {
                                    let c = b.c_u64(u64::from(k) * 4);
                                    let a = b.alloc_id();
                                    push_inst(&mut body, OP_I_ADD, &[t_u64, a, full_addr, c]);
                                    a
                                };
                                let loaded = bda_load_u32(&mut b, &mut body, elem_addr);
                                if let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::V(reg + k)).map(|w| w.1) {
                                    vals.insert(w, loaded);
                                }
                            }
                        }
                    } else if let Some(d) = *data {
                        for k in 0..dwords {
                            let elem_addr = if k == 0 {
                                full_addr
                            } else {
                                let c = b.c_u64(u64::from(k) * 4);
                                let a = b.alloc_id();
                                push_inst(&mut body, OP_I_ADD, &[t_u64, a, full_addr, c]);
                                a
                            };
                            let val = read_op(&mut b, &vals, inst, d, k);
                            bda_store_u32(&mut b, &mut body, elem_addr, val);
                        }
                    }
                }
                Fields::Flat { dst, addr, data, saddr, offset, .. } => {
                    let base_addr = match (saddr, addr) {
                        (Some(sa), Some(va)) => {
                            let slo = read_op(&mut b, &vals, inst, *sa, 0);
                            let shi = read_op(&mut b, &vals, inst, *sa, 1);
                            let base64 = make_u64(&mut b, &mut body, slo, shi);
                            let voff = read_op(&mut b, &vals, inst, *va, 0);
                            let voff64 = b.alloc_id();
                            push_inst(&mut body, OP_U_CONVERT, &[t_u64, voff64, voff]);
                            let sum = b.alloc_id();
                            push_inst(&mut body, OP_I_ADD, &[t_u64, sum, base64, voff64]);
                            sum
                        }
                        (None, Some(va)) => {
                            let vlo = read_op(&mut b, &vals, inst, *va, 0);
                            let vhi = read_op(&mut b, &vals, inst, *va, 1);
                            make_u64(&mut b, &mut body, vlo, vhi)
                        }
                        _ => {
                            return Err(ShaderError::Unsupported {
                                offset: inst.machine.offset,
                                what: "flat/global instruction without address operand",
                            });
                        }
                    };
                    let full_addr = if *offset != 0 {
                        let c_off = b.c_u64(i64::from(*offset) as u64);
                        let sum = b.alloc_id();
                        push_inst(&mut body, OP_I_ADD, &[t_u64, sum, base_addr, c_off]);
                        sum
                    } else {
                        base_addr
                    };

                    if name.contains("_atomic_") {
                        let (phys, safe) = resolve_bda(&mut b, &mut body, full_addr);
                        let store_phys = b.alloc_id();
                        push_inst(&mut body, OP_SELECT, &[t_u64, store_phys, safe, phys, bda_sink_store_u64]);
                        let ptr = b.alloc_id();
                        push_inst(&mut body, OP_CONVERT_U_TO_PTR, &[t_ptr_bda_u32, ptr, store_phys]);
                        let old = b.alloc_id();
                        if matches!(name, "global_atomic_cmpswap" | "flat_atomic_cmpswap" | "global_atomic_fcmpswap" | "flat_atomic_fcmpswap") {
                            let val = data.map(|d| read_op(&mut b, &vals, inst, d, 0)).unwrap_or(c_zero);
                            let cmp = data.map(|d| read_op(&mut b, &vals, inst, d, 1)).unwrap_or(c_zero);
                            push_inst(
                                &mut body,
                                OP_ATOMIC_COMPARE_EXCHANGE,
                                &[t_u32, old, ptr, c_scope_dev, c_sem_none, c_sem_none, val, cmp],
                            );
                        } else if matches!(name, "global_atomic_inc" | "flat_atomic_inc" | "global_atomic_dec" | "flat_atomic_dec") {
                            let one = b.c_u32(1);
                            let op = if name.ends_with("_inc") { OP_ATOMIC_I_ADD } else { OP_ATOMIC_I_SUB };
                            push_inst(&mut body, op, &[t_u32, old, ptr, c_scope_dev, c_sem_none, one]);
                        } else {
                            let atomic_op = match name {
                                "global_atomic_add" | "flat_atomic_add" | "global_atomic_add_x2" | "flat_atomic_add_x2" => OP_ATOMIC_I_ADD,
                                "global_atomic_sub" | "flat_atomic_sub" | "global_atomic_csub" | "flat_atomic_csub" | "global_atomic_sub_x2" | "flat_atomic_sub_x2" => OP_ATOMIC_I_SUB,
                                "global_atomic_swap" | "flat_atomic_swap" | "global_atomic_swap_x2" | "flat_atomic_swap_x2" => OP_ATOMIC_EXCHANGE,
                                "global_atomic_umin" | "flat_atomic_umin" | "global_atomic_fmin" | "flat_atomic_fmin" | "global_atomic_umin_x2" | "flat_atomic_umin_x2" => OP_ATOMIC_U_MIN,
                                "global_atomic_umax" | "flat_atomic_umax" | "global_atomic_fmax" | "flat_atomic_fmax" | "global_atomic_umax_x2" | "flat_atomic_umax_x2" => OP_ATOMIC_U_MAX,
                                "global_atomic_smin" | "flat_atomic_smin" | "global_atomic_smin_x2" | "flat_atomic_smin_x2" => OP_ATOMIC_S_MIN,
                                "global_atomic_smax" | "flat_atomic_smax" | "global_atomic_smax_x2" | "flat_atomic_smax_x2" => OP_ATOMIC_S_MAX,
                                "global_atomic_and" | "flat_atomic_and" | "global_atomic_and_x2" | "flat_atomic_and_x2" => OP_ATOMIC_AND,
                                "global_atomic_or" | "flat_atomic_or" | "global_atomic_or_x2" | "flat_atomic_or_x2" => OP_ATOMIC_OR,
                                "global_atomic_xor" | "flat_atomic_xor" | "global_atomic_xor_x2" | "flat_atomic_xor_x2" => OP_ATOMIC_XOR,
                                _ => {
                                    return Err(ShaderError::Unsupported {
                                        offset: inst.machine.offset,
                                        what: "unsupported global/flat atomic opcode in SPIR-V emitter",
                                    });
                                }
                            };
                            let val = data.map(|d| read_op(&mut b, &vals, inst, d, 0)).unwrap_or(c_zero);
                            push_inst(&mut body, atomic_op, &[t_u32, old, ptr, c_scope_dev, c_sem_none, val]);
                        }
                        if let Some(Operand::Vector { reg, .. }) = *dst
                            && let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::V(reg)).map(|w| w.1)
                        {
                            vals.insert(w, old);
                        }
                        continue;
                    }

                    if matches!(
                        name,
                        "global_load_ubyte"
                            | "flat_load_ubyte"
                            | "global_load_sbyte"
                            | "flat_load_sbyte"
                            | "global_load_ushort"
                            | "flat_load_ushort"
                            | "global_load_sshort"
                            | "flat_load_sshort"
                    ) {
                        let mask_align = b.c_u64(!3u64);
                        let aligned_addr = b.alloc_id();
                        push_inst(&mut body, OP_BITWISE_AND, &[t_u64, aligned_addr, full_addr, mask_align]);
                        let word = bda_load_u32(&mut b, &mut body, aligned_addr);
                        let c3_64 = b.c_u64(3);
                        let byte_off64 = b.alloc_id();
                        push_inst(&mut body, OP_BITWISE_AND, &[t_u64, byte_off64, full_addr, c3_64]);
                        let byte_off = b.alloc_id();
                        push_inst(&mut body, OP_U_CONVERT, &[t_u32, byte_off, byte_off64]);
                        let c3 = b.c_u32(3);
                        let bit_off = b.alloc_id();
                        push_inst(&mut body, OP_SHIFT_LEFT_LOGICAL, &[t_u32, bit_off, byte_off, c3]);
                        let bits = if name.contains("byte") { b.c_u32(8) } else { b.c_u32(16) };
                        let val = if name.contains("_sbyte") || name.contains("_sshort") {
                            let wi = to_i32(&mut b, &mut body, word);
                            let ex = b.alloc_id();
                            push_inst(&mut body, OP_BIT_FIELD_S_EXTRACT, &[t_i32, ex, wi, bit_off, bits]);
                            to_u32(&mut b, &mut body, ex)
                        } else {
                            let ex = b.alloc_id();
                            push_inst(&mut body, OP_BIT_FIELD_U_EXTRACT, &[t_u32, ex, word, bit_off, bits]);
                            ex
                        };
                        if let Some(Operand::Vector { reg, .. }) = *dst
                            && let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::V(reg)).map(|w| w.1)
                        {
                            vals.insert(w, val);
                        }
                        continue;
                    }

                    let dwords: u8 = match name {
                        "global_load_dword" | "flat_load_dword" | "global_store_dword" | "flat_store_dword" => 1,
                        "global_load_dwordx2" | "flat_load_dwordx2" | "global_store_dwordx2" | "flat_store_dwordx2" => 2,
                        "global_load_dwordx3" | "flat_load_dwordx3" | "global_store_dwordx3" | "flat_store_dwordx3" => 3,
                        "global_load_dwordx4" | "flat_load_dwordx4" | "global_store_dwordx4" | "flat_store_dwordx4" => 4,
                        _ => {
                            return Err(ShaderError::Unsupported {
                                offset: inst.machine.offset,
                                what: "unsupported flat/global memory opcode in SPIR-V emitter",
                            });
                        }
                    };
                    if name.contains("_load_") {
                        if let Some(Operand::Vector { reg, .. }) = *dst {
                            for k in 0..dwords {
                                let elem_addr = if k == 0 {
                                    full_addr
                                } else {
                                    let c = b.c_u64(u64::from(k) * 4);
                                    let a = b.alloc_id();
                                    push_inst(&mut body, OP_I_ADD, &[t_u64, a, full_addr, c]);
                                    a
                                };
                                let loaded = bda_load_u32(&mut b, &mut body, elem_addr);
                                if let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::V(reg + k)).map(|w| w.1) {
                                    vals.insert(w, loaded);
                                }
                            }
                        }
                    } else if let Some(d) = *data {
                        for k in 0..dwords {
                            let elem_addr = if k == 0 {
                                full_addr
                            } else {
                                let c = b.c_u64(u64::from(k) * 4);
                                let a = b.alloc_id();
                                push_inst(&mut body, OP_I_ADD, &[t_u64, a, full_addr, c]);
                                a
                            };
                            let val = read_op(&mut b, &vals, inst, d, k);
                            bda_store_u32(&mut b, &mut body, elem_addr, val);
                        }
                    }
                }
                Fields::Image { data, addr, rsrc, sampler, dmask, .. } => {
                    let Some((t_img2d, t_sampler, t_sampled_img, t_storage_img, v_tex, v_samp, v_uav_img, tex_values, samp_values)) = &img_info else {
                        return Err(ShaderError::Unsupported { offset: inst.machine.offset, what: "image unavailable" });
                    };
                    // Map this instruction's `rsrc`/`sampler` Value to its slot.
                    let tex_slot = match rsrc {
                        Operand::Scalar { code, .. } => inst
                            .read(Reg::S(*code))
                            .and_then(|v| tex_values.iter().position(|&t| t == v))
                            .unwrap_or(0),
                        _ => 0,
                    };
                    let samp_slot = match sampler {
                        Some(Operand::Scalar { code, .. }) => inst
                            .read(Reg::S(*code))
                            .and_then(|v| samp_values.iter().position(|&t| t == v))
                            .unwrap_or(0),
                        _ => 0,
                    };
                    // No variable to bind: refuse rather than emit id 0
                    // (spirv-val: "Id is 0"; a driver may crash on it).
                    let v_tex = match v_tex.get(tex_slot).or(v_tex.first()) {
                        Some(&v) => v,
                        None if name.starts_with("image_store") => 0,
                        None => {
                            return Err(ShaderError::Unsupported {
                                offset: inst.machine.offset,
                                what: "an image read with no texture binding traced",
                            });
                        }
                    };
                    let v_samp = match v_samp.get(samp_slot).or(v_samp.first()) {
                        Some(&v) => v,
                        None if name.starts_with("image_store") || name.starts_with("image_load") => 0,
                        None => {
                            return Err(ShaderError::Unsupported {
                                offset: inst.machine.offset,
                                what: "an image sample with no sampler binding traced",
                            });
                        }
                    };
                    let (t_img2d, t_sampler, t_sampled_img, t_storage_img) = (*t_img2d, *t_sampler, *t_sampled_img, *t_storage_img);
                    let v_uav_img = *v_uav_img;
                    let get_addr = |b: &mut SpirvBuilder, idx: usize| -> u32 {
                        match addr.as_slice() {
                            [op] => read_op(b, &vals, inst, *op, idx as u8),
                            many => many.get(idx).map_or(c_zero, |&op| read_op(b, &vals, inst, op, 0)),
                        }
                    };
                    let a0 = get_addr(&mut b, 0);
                    let a1 = get_addr(&mut b, 1);
                    if name.starts_with("image_store") {
                        let img = b.alloc_id();
                        push_inst(&mut body, OP_LOAD, &[t_storage_img, img, v_uav_img]);
                        let x = to_i32(&mut b, &mut body, a0);
                        let y = to_i32(&mut b, &mut body, a1);
                        let coord = b.alloc_id();
                        push_inst(&mut body, OP_COMPOSITE_CONSTRUCT, &[t_v2i32, coord, x, y]);
                        let c_fzero = b.c_f32(0.0);
                        let mut ch = [c_fzero; 4];
                        let mut slot = 0u8;
                        for (c, chan) in ch.iter_mut().enumerate() {
                            if (*dmask >> c) & 1 != 0 {
                                let u = read_op(&mut b, &vals, inst, *data, slot);
                                *chan = to_f32(&mut b, &mut body, u);
                                slot += 1;
                            }
                        }
                        let texel = b.alloc_id();
                        push_inst(&mut body, OP_COMPOSITE_CONSTRUCT, &[t_v4f32, texel, ch[0], ch[1], ch[2], ch[3]]);
                        push_inst(&mut body, OP_IMAGE_WRITE, &[img, coord, texel]);
                    } else {
                        let texel = if name.starts_with("image_load") {
                            let img = b.alloc_id();
                            push_inst(&mut body, OP_LOAD, &[t_img2d, img, v_tex]);
                            let x = to_i32(&mut b, &mut body, a0);
                            let y = to_i32(&mut b, &mut body, a1);
                            let coord = b.alloc_id();
                            push_inst(&mut body, OP_COMPOSITE_CONSTRUCT, &[t_v2i32, coord, x, y]);
                            let out = b.alloc_id();
                            push_inst(&mut body, OP_IMAGE_FETCH, &[t_v4f32, out, img, coord]);
                            out
                        } else {
                            let img = b.alloc_id();
                            push_inst(&mut body, OP_LOAD, &[t_img2d, img, v_tex]);
                            let samp = b.alloc_id();
                            push_inst(&mut body, OP_LOAD, &[t_sampler, samp, v_samp]);
                            let simg = b.alloc_id();
                            push_inst(&mut body, OP_SAMPLED_IMAGE, &[t_sampled_img, simg, img, samp]);
                            let u = to_f32(&mut b, &mut body, a0);
                            let v_coord = to_f32(&mut b, &mut body, a1);
                            let uv = b.alloc_id();
                            push_inst(&mut body, OP_COMPOSITE_CONSTRUCT, &[t_v2f32, uv, u, v_coord]);
                            let lod = b.c_f32(0.0);
                            let out = b.alloc_id();
                            push_inst(&mut body, OP_IMAGE_SAMPLE_EXPLICIT_LOD, &[t_v4f32, out, simg, uv, 0x2, lod]);
                            out
                        };
                        if let Operand::Vector { reg, .. } = *data {
                            let mut slot = 0u8;
                            for c in 0..4 {
                                if (*dmask >> c) & 1 != 0 {
                                    let comp = b.alloc_id();
                                    push_inst(&mut body, OP_COMPOSITE_EXTRACT, &[t_f32, comp, texel, c]);
                                    let bits = to_u32(&mut b, &mut body, comp);
                                    if let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::V(reg + slot)).map(|w| w.1) {
                                        vals.insert(w, bits);
                                    }
                                    slot += 1;
                                }
                            }
                        }
                    }
                }
                Fields::Vintrp { dst, attr, .. } => {
                    let val = if let Operand::Attr { index, chan, .. } = *attr
                        && let Some(&var) = attr_vars.get(&index)
                    {
                        let loaded = b.alloc_id();
                        push_inst(&mut body, OP_LOAD, &[t_v4f32, loaded, var]);
                        let comp = b.alloc_id();
                        push_inst(&mut body, OP_COMPOSITE_EXTRACT, &[t_f32, comp, loaded, u32::from(chan)]);
                        to_u32(&mut b, &mut body, comp)
                    } else {
                        c_zero
                    };
                    if let Operand::Vector { reg, .. } = *dst
                        && let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::V(reg)).map(|w| w.1)
                    {
                        vals.insert(w, val);
                    }
                }
                Fields::Exp { target, src, compr, .. } => {
                    if let Some(&var) = exp_vars.get(target) {
                        let c_fzero = b.c_f32(0.0);
                        let ch = [0, 1, 2, 3].map(|i| {
                            src[i].map_or(c_fzero, |op| {
                                let u = read_op(&mut b, &vals, inst, op, 0);
                                if *compr {
                                    // Two f16 channels packed per VGPR: unpack and
                                    // take component (i % 2).
                                    let uv = b.alloc_id();
                                    push_inst(&mut body, OP_EXT_INST, &[t_v2f32, uv, glsl_ext, GLSL_UNPACK_HALF_2X16, u]);
                                    let comp = b.alloc_id();
                                    push_inst(&mut body, OP_COMPOSITE_EXTRACT, &[t_f32, comp, uv, (i % 2) as u32]);
                                    comp
                                } else {
                                    to_f32(&mut b, &mut body, u)
                                }
                            })
                        });
                        let vec = b.alloc_id();
                        push_inst(&mut body, OP_COMPOSITE_CONSTRUCT, &[t_v4f32, vec, ch[0], ch[1], ch[2], ch[3]]);
                        push_inst(&mut body, OP_STORE, &[var, vec]);
                    }
                }
            }
        }

        // Emit structured merge + block terminator.
        active_trampolines.retain(|&(_, m, _)| rpo_pos[bi] < rpo_pos[m]);
        let mut target_label = |target: usize,
                                plbl: u32,
                                tramps: &[(usize, usize, u32)],
                                b: &mut SpirvBuilder,
                                tramp_preds: &mut HashMap<u32, Vec<u32>>|
         -> u32 {
            match tramps
                .iter()
                .rev()
                .find(|&&(hdr, m, _)| target == m && dominates(&merges.idom, &rpo_pos, hdr, bi))
            {
                Some(&(_, m, tl)) => {
                    redirected_preds.insert((m, bi), tl);
                    let list = tramp_preds.entry(tl).or_default();
                    if !list.contains(&plbl) {
                        list.push(plbl);
                    }
                    tl
                }
                None => {
                    let tblk = &program.blocks[target];
                    if tblk.phis.is_empty()
                        && tblk.insts.iter().all(|i| matches!(i.machine.name(), Some("s_endpgm" | "s_nop" | "s_waitcnt" | "s_waitcnt_vscnt")))
                        && matches!(tblk.exit, Exit::End | Exit::Indirect)
                        && !dominates(&merges.idom, &rpo_pos, bi, target)
                    {
                        let rl = b.alloc_id();
                        cloned_returns.push(rl);
                        rl
                    } else {
                        block_labels[target]
                    }
                }
            }
        };
        let merge_escapes_enclosing_loop = |merge: usize| -> bool {
            let n = program.blocks.len();
            merges.loops.iter().any(|(&lh, &(lm, cont))| {
                lh != bi
                    && dominates(&merges.idom, &rpo_pos, lh, bi)
                    && (lm >= n || (rpo_pos[bi] < rpo_pos[lm] && !dominates(&merges.idom, &rpo_pos, lm, bi)))
                    && (merge == cont
                        || dominates(&merges.idom, &rpo_pos, cont, merge)
                        || (lm < n
                            && (rpo_pos[merge] >= rpo_pos[lm]
                                || dominates(&merges.idom, &rpo_pos, lm, merge))))
            })
        };
        let mut emit_loop_merge = |merge: usize, cont: usize, body: &mut Vec<u32>, active_trampolines: &mut Vec<(usize, usize, u32)>| {
            if merge >= program.blocks.len() {
                let ul = b.alloc_id();
                unreachable_merges.push(ul);
                push_inst(body, OP_LOOP_MERGE, &[ul, block_labels[cont], 0]);
            } else if dominates(&merges.idom, &rpo_pos, bi, merge)
                && !merge_escapes_enclosing_loop(merge)
                && claimed_merges.insert(merge)
            {
                push_inst(body, OP_LOOP_MERGE, &[block_labels[merge], block_labels[cont], 0]);
            } else {
                let tl = b.alloc_id();
                let next_lbl = if let Some(&(_, _, outer_tl)) = active_trampolines
                    .iter()
                    .rev()
                    .find(|&&(hdr, m, _)| m == merge && dominates(&merges.idom, &rpo_pos, hdr, bi))
                {
                    tramp_preds.entry(outer_tl).or_default().push(tl);
                    outer_tl
                } else {
                    block_labels[merge]
                };
                extra_trampolines.push((tl, merge, next_lbl));
                active_trampolines.push((bi, merge, tl));
                push_inst(body, OP_LOOP_MERGE, &[tl, block_labels[cont], 0]);
            }
        };
        match blk.exit {
            Exit::Jump(target) => {
                if let Some(&(merge, cont)) = merges.loops.get(&bi) {
                    emit_loop_merge(merge, cont, &mut body, &mut active_trampolines);
                }
                let exit_lbl = block_exit_labels[bi];
                let lbl = target_label(target, exit_lbl, &active_trampolines, &mut b, &mut tramp_preds);
                spv_edges.entry(lbl).or_default().push(exit_lbl);
                push_inst(&mut body, OP_BRANCH, &[lbl]);
            }
            Exit::Branch { taken, not_taken } => {
                let mut exit_lbl = block_labels[bi];
                if let Some(&(merge, cont)) = merges.loops.get(&bi) {
                    emit_loop_merge(merge, cont, &mut body, &mut active_trampolines);
                    // A loop header whose conditional branch stays inside the loop
                    // on both arms must split out a body block for its selection merge.
                    if taken != merge && not_taken != merge && taken != cont && not_taken != cont {
                        let body_hdr = b.alloc_id();
                        exit_lbl = body_hdr;
                        block_exit_labels[bi] = body_hdr;
                        push_inst(&mut body, OP_BRANCH, &[body_hdr]);
                        push_inst(&mut body, OP_LABEL, &[body_hdr]);
                        let sel_merge = merges.ipdom[bi];
                        if sel_merge < program.blocks.len() && sel_merge != bi {
                            if dominates(&merges.idom, &rpo_pos, bi, sel_merge)
                                && !merge_escapes_enclosing_loop(sel_merge)
                                && sel_merge != merge
                                && sel_merge != cont
                                && claimed_merges.insert(sel_merge)
                            {
                                push_inst(&mut body, OP_SELECTION_MERGE, &[block_labels[sel_merge], 0]);
                            } else {
                                let tl = b.alloc_id();
                                let next_lbl = if let Some(&(_, _, outer_tl)) = active_trampolines
                                    .iter()
                                    .rev()
                                    .find(|&&(hdr, m, _)| m == sel_merge && dominates(&merges.idom, &rpo_pos, hdr, bi))
                                {
                                    tramp_preds.entry(outer_tl).or_default().push(tl);
                                    outer_tl
                                } else {
                                    block_labels[sel_merge]
                                };
                                extra_trampolines.push((tl, sel_merge, next_lbl));
                                active_trampolines.push((bi, sel_merge, tl));
                                push_inst(&mut body, OP_SELECTION_MERGE, &[tl, 0]);
                            }
                        } else {
                            let ul = b.alloc_id();
                            unreachable_merges.push(ul);
                            push_inst(&mut body, OP_SELECTION_MERGE, &[ul, 0]);
                        }
                    }
                } else if let Some(&merge) = merges.selections.get(&bi) {
                    if dominates(&merges.idom, &rpo_pos, bi, merge)
                        && !merge_escapes_enclosing_loop(merge)
                        && claimed_merges.insert(merge)
                    {
                        push_inst(&mut body, OP_SELECTION_MERGE, &[block_labels[merge], 0]);
                    } else {
                        let tl = b.alloc_id();
                        let next_lbl = if let Some(&(_, _, outer_tl)) = active_trampolines
                            .iter()
                            .rev()
                            .find(|&&(hdr, m, _)| m == merge && dominates(&merges.idom, &rpo_pos, hdr, bi))
                        {
                            tramp_preds.entry(outer_tl).or_default().push(tl);
                            outer_tl
                        } else {
                            block_labels[merge]
                        };
                        extra_trampolines.push((tl, merge, next_lbl));
                        active_trampolines.push((bi, merge, tl));
                        push_inst(&mut body, OP_SELECTION_MERGE, &[tl, 0]);
                    }
                } else {
                    let is_loop_latch = merges.loops.iter().any(|(&lh, &(lm, cont))| {
                        cont == bi && ((taken == lh && not_taken == lm) || (not_taken == lh && taken == lm))
                    });
                    if !is_loop_latch {
                        let ul = b.alloc_id();
                        unreachable_merges.push(ul);
                        push_inst(&mut body, OP_SELECTION_MERGE, &[ul, 0]);
                    }
                }
                let cond = branch_cond.unwrap_or_else(|| {
                    let c = b.alloc_id();
                    push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, c, c_zero, c_zero]);
                    c
                });
                let taken_lbl = target_label(taken, exit_lbl, &active_trampolines, &mut b, &mut tramp_preds);
                let not_taken_lbl = target_label(not_taken, exit_lbl, &active_trampolines, &mut b, &mut tramp_preds);
                spv_edges.entry(taken_lbl).or_default().push(exit_lbl);
                spv_edges.entry(not_taken_lbl).or_default().push(exit_lbl);
                push_inst(
                    &mut body,
                    OP_BRANCH_CONDITIONAL,
                    &[cond, taken_lbl, not_taken_lbl],
                );
            }
            Exit::End | Exit::Indirect => {
                push_inst(&mut body, OP_RETURN, &[]);
            }
        }

        block_bodies[bi] = Some((block_labels[bi], phis, body));
    }

    let mut tramp_phi_ids: HashMap<(usize, u32, usize), u32> = HashMap::new();
    let mut tramp_blocks: HashMap<usize, Vec<(u32, Vec<u32>)>> = HashMap::new();
    for (tl, merge_bi, next_lbl) in extra_trampolines.into_iter().rev() {
        let mut tinsts = Vec::new();
        push_inst(&mut tinsts, OP_LABEL, &[tl]);
        if let Some(preds) = tramp_preds.get(&tl)
            && !preds.is_empty()
            && let Some((_, merge_phis, _)) = block_bodies[merge_bi].as_ref()
        {
            for (pi, phi) in merge_phis.iter().enumerate() {
                let tid = b.alloc_id();
                let mut ops = vec![phi.result_ty, tid];
                for &pred_lbl in preds {
                    let mut arg_val = if let Some(&inner_tid) = tramp_phi_ids.get(&(merge_bi, pred_lbl, pi)) {
                        inner_tid
                    } else {
                        phi.preds
                            .iter()
                            .zip(&phi.args)
                            .find(|&(&pp, _)| block_exit_labels[pp] == pred_lbl)
                            .and_then(|(_, &a)| vals.get(&a).copied())
                            .unwrap_or(c_zero)
                    };
                    if phi.result_ty == t_u32 {
                        arg_val = b.bool_as_u32.get(&arg_val).copied().unwrap_or(arg_val);
                    }
                    ops.push(arg_val);
                    ops.push(pred_lbl);
                }
                push_inst(&mut tinsts, OP_PHI, &ops);
                tramp_phi_ids.insert((merge_bi, tl, pi), tid);
            }
        }
        push_inst(&mut tinsts, OP_BRANCH, &[next_lbl]);
        spv_edges.entry(next_lbl).or_default().push(tl);
        tramp_blocks.entry(merge_bi).or_default().push((tl, tinsts));
    }

    // Assemble blocks in RPO order with resolved Phi incoming operands.
    for &bi in &rpo {
        if let Some(tlist) = tramp_blocks.remove(&bi) {
            for (_tl, tinsts) in tlist {
                b.functions.extend_from_slice(&tinsts);
            }
        }
        let Some((label, phis, body)) = block_bodies[bi].take() else {
            continue;
        };
        push_inst(&mut b.functions, OP_LABEL, &[label]);
        let preds_for_bi = spv_edges.get(&label).cloned().unwrap_or_default();
        for (pi, phi) in phis.into_iter().enumerate() {
            let mut ops = vec![phi.result_ty, phi.result_id];
            // Block 0 also has the synthetic `prelude_label` predecessor for
            // initial inputs if it is a loop header.
            if bi == 0
                && let Some(&(_, init_val)) = program.inputs.iter().find(|&&(r, _)| r == phi.reg)
                && let Some(&spv_in) = vals.get(&init_val)
            {
                let in_val = if phi.result_ty == t_u32 {
                    b.bool_as_u32.get(&spv_in).copied().unwrap_or(spv_in)
                } else {
                    spv_in
                };
                ops.push(in_val);
                ops.push(prelude_label);
            }
            for &pred_lbl in &preds_for_bi {
                if let Some(&tid) = tramp_phi_ids.get(&(bi, pred_lbl, pi)) {
                    ops.push(tid);
                    ops.push(pred_lbl);
                } else {
                    let mut spv_val = phi
                        .preds
                        .iter()
                        .zip(&phi.args)
                        .find(|&(&pp, _)| block_exit_labels[pp] == pred_lbl)
                        .and_then(|(_, &arg)| vals.get(&arg).copied())
                        .unwrap_or(c_zero);
                    if phi.result_ty == t_u32 {
                        spv_val = b.bool_as_u32.get(&spv_val).copied().unwrap_or(spv_val);
                    }
                    ops.push(spv_val);
                    ops.push(pred_lbl);
                }
            }
            push_inst(&mut b.functions, OP_PHI, &ops);
        }
        b.functions.extend_from_slice(&body);
    }
    for rl in cloned_returns {
        push_inst(&mut b.functions, OP_LABEL, &[rl]);
        push_inst(&mut b.functions, OP_RETURN, &[]);
    }
    for ul in unreachable_merges {
        push_inst(&mut b.functions, OP_LABEL, &[ul]);
        push_inst(&mut b.functions, OP_UNREACHABLE, &[]);
    }

    push_inst(&mut b.functions, OP_FUNCTION_END, &[]);

    if check_cfg && validate_emitted_cfg(&b.functions).is_err() {
        return Err(ShaderError::Unsupported {
            offset: 0,
            what: "unstructured SPIR-V CFG",
        });
    }

    Ok(SpirvShader {
        words: b.finish(),
        local_size,
        push_constant_dwords: push_dwords,
        required_subgroup_size: if program.wave64 { Some(64) } else { Some(32) },
    })
}

/// The in-process structured-CFG check over a whole module (`words` with
/// its 5-word header): the first rule it finds broken, with block labels.
pub fn check_structured_cfg(words: &[u32]) -> Result<(), String> {
    validate_emitted_cfg(words.get(5..).unwrap_or(&[]))
}

/// Fast in-process SPIR-V structured-CFG validator that rejects modules whose
/// selection/loop constructs have unstructured exits before handing them to
/// Vulkan drivers (which may segfault on invalid CFG).
fn validate_emitted_cfg(fn_words: &[u32]) -> Result<(), String> {
    let mut lbl_to_idx: HashMap<u32, usize> = HashMap::new();
    let mut succ_lbls: Vec<Vec<u32>> = Vec::new();
    let mut sel_merge_lbl: Vec<Option<u32>> = Vec::new();
    let mut loop_merge_lbl: Vec<Option<(u32, u32)>> = Vec::new();
    let mut is_cond: Vec<bool> = Vec::new();

    let mut cur: Option<usize> = None;
    let mut i = 0usize;
    while i < fn_words.len() {
        let w0 = fn_words[i];
        let wc = (w0 >> 16) as usize;
        let op = (w0 & 0xffff) as u16;
        if wc == 0 || i + wc > fn_words.len() {
            return Err("malformed instruction".to_string());
        }
        let ops = &fn_words[i + 1..i + wc];
        match op {
            OP_LABEL if !ops.is_empty() => {
                let idx = succ_lbls.len();
                lbl_to_idx.insert(ops[0], idx);
                succ_lbls.push(Vec::new());
                sel_merge_lbl.push(None);
                loop_merge_lbl.push(None);
                is_cond.push(false);
                cur = Some(idx);
            }
            OP_SELECTION_MERGE if !ops.is_empty() => {
                if let Some(c) = cur {
                    sel_merge_lbl[c] = Some(ops[0]);
                }
            }
            OP_LOOP_MERGE if ops.len() >= 2 => {
                if let Some(c) = cur {
                    loop_merge_lbl[c] = Some((ops[0], ops[1]));
                }
            }
            OP_BRANCH if !ops.is_empty() => {
                if let Some(c) = cur {
                    succ_lbls[c].push(ops[0]);
                }
            }
            OP_BRANCH_CONDITIONAL if ops.len() >= 3 => {
                if let Some(c) = cur {
                    is_cond[c] = true;
                    succ_lbls[c].push(ops[1]);
                    succ_lbls[c].push(ops[2]);
                }
            }
            _ => {}
        }
        i += wc;
    }

    let n = succ_lbls.len();
    if n == 0 {
        return Err("no blocks".to_string());
    }
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (u, sl) in succ_lbls.iter().enumerate() {
        for &l in sl {
            let Some(&v) = lbl_to_idx.get(&l) else {
                return Err("branch to an unknown label".to_string());
            };
            succs[u].push(v);
            preds[v].push(u);
        }
    }

    // RPO from block 0.
    let mut visited = vec![false; n];
    let mut post = Vec::with_capacity(n);
    fn dfs(u: usize, succs: &[Vec<usize>], vis: &mut [bool], post: &mut Vec<usize>) {
        vis[u] = true;
        for &v in &succs[u] {
            if !vis[v] {
                dfs(v, succs, vis, post);
            }
        }
        post.push(u);
    }
    dfs(0, &succs, &mut visited, &mut post);
    post.reverse();
    let rpo = post;
    let mut rpo_pos = vec![usize::MAX; n];
    for (pos, &b) in rpo.iter().enumerate() {
        rpo_pos[b] = pos;
    }

    // Immediate dominators (Cooper-Harvey-Kennedy).
    let mut idom = vec![usize::MAX; n];
    idom[0] = 0;
    let mut changed = true;
    while changed {
        changed = false;
        for &b in &rpo[1..] {
            let mut new_idom = usize::MAX;
            for &p in &preds[b] {
                if idom[p] != usize::MAX {
                    new_idom = if new_idom == usize::MAX {
                        p
                    } else {
                        let (mut a, mut c) = (p, new_idom);
                        while a != c {
                            while rpo_pos[a] > rpo_pos[c] {
                                a = idom[a];
                            }
                            while rpo_pos[c] > rpo_pos[a] {
                                c = idom[c];
                            }
                        }
                        a
                    };
                }
            }
            if new_idom != usize::MAX && idom[b] != new_idom {
                idom[b] = new_idom;
                changed = true;
            }
        }
    }

    let loops: Vec<(usize, usize, usize)> = loop_merge_lbl
        .iter()
        .enumerate()
        .filter_map(|(h, lm)| {
            let (ml, cl) = (*lm)?;
            if rpo_pos[h] == usize::MAX {
                return None;
            }
            Some((h, *lbl_to_idx.get(&ml)?, *lbl_to_idx.get(&cl)?))
        })
        .collect();

    let mut lbl_of = vec![0u32; n];
    for (&l, &i) in &lbl_to_idx {
        lbl_of[i] = l;
    }
    // Check back-edges only target loop headers.
    let loop_hdrs: HashSet<usize> = loops.iter().map(|&(h, _, _)| h).collect();
    for &u in &rpo {
        for &v in &succs[u] {
            if rpo_pos[v] <= rpo_pos[u] && !loop_hdrs.contains(&v) {
                return Err(format!(
                    "back-edge %{} -> %{} to a block that is not a loop header",
                    lbl_of[u], lbl_of[v]
                ));
            }
        }
    }

    // Check every selection construct has only structured exits.
    for &h in &rpo {
        let Some(ml) = sel_merge_lbl[h] else {
            continue;
        };
        let Some(&m) = lbl_to_idx.get(&ml) else {
            return Err("unknown selection merge label".to_string());
        };
        if rpo_pos[m] != usize::MAX && !dominates(&idom, &rpo_pos, h, m) {
            return Err("selection header does not dominate its merge".to_string());
        }
        // Innermost enclosing loop (if any) gives legal break/continue exits.
        let inner_loop = loops
            .iter()
            .filter(|&&(lh, lm, _)| {
                lh != h
                    && dominates(&idom, &rpo_pos, lh, h)
                    && (rpo_pos[lm] == usize::MAX || !dominates(&idom, &rpo_pos, lm, h))
            })
            .max_by_key(|&&(lh, _, _)| rpo_pos[lh])
            .copied();
        for &b in &rpo {
            if !dominates(&idom, &rpo_pos, h, b) {
                continue;
            }
            if rpo_pos[m] != usize::MAX && dominates(&idom, &rpo_pos, m, b) {
                continue;
            }
            // The enclosing loop's continue construct (blocks its continue
            // target dominates, with the back-edge) is the loop's, not this
            // selection's, even where the selection header dominates it.
            if let Some((_, _, lc)) = inner_loop
                && dominates(&idom, &rpo_pos, lc, b)
            {
                continue;
            }
            for &s in &succs[b] {
                if dominates(&idom, &rpo_pos, h, s) || s == m {
                    continue;
                }
                if let Some((_, lm, lc)) = inner_loop
                    && (s == lm || s == lc)
                {
                    continue;
                }
                return Err(format!(
                    "block %{} exits the selection headed by %{} (merge %{}) to %{}, not a structured exit",
                    lbl_of[b], lbl_of[h], ml, lbl_of[s]
                ));
            }
        }
    }
    check_ssa_dominance(fn_words, &lbl_to_idx, &idom, &rpo_pos)
}

/// SSA check: every use of a function-local value must be dominated by its
/// definition (OpPhi: the definition must dominate the incoming parent block).
/// Only opcodes whose operand layout is known are checked.
fn check_ssa_dominance(
    fn_words: &[u32],
    lbl_to_idx: &HashMap<u32, usize>,
    idom: &[usize],
    rpo_pos: &[usize],
) -> Result<(), String> {
    // (op, operands, block index, position in function)
    let mut insts: Vec<(u16, &[u32], usize)> = Vec::new();
    let mut def: HashMap<u32, (usize, usize)> = HashMap::new(); // id -> (block, pos)
    let mut cur: Option<usize> = None;
    let mut nblk = 0usize;
    let mut i = 0usize;
    while i < fn_words.len() {
        let w0 = fn_words[i];
        let wc = (w0 >> 16) as usize;
        let op = (w0 & 0xffff) as u16;
        if wc == 0 || i + wc > fn_words.len() {
            return Err("malformed instruction".to_string());
        }
        let ops = &fn_words[i + 1..i + wc];
        if op == OP_LABEL {
            cur = Some(nblk);
            nblk += 1;
        } else if let Some(b) = cur {
            let has_result = matches!(op, OP_PHI | OP_EXT_INST | OP_VARIABLE | OP_LOAD)
                || (80..=100).contains(&op)
                || (109..=145).contains(&op)
                || (164..=199).contains(&op);
            if has_result && ops.len() >= 2 {
                def.insert(ops[1], (b, insts.len()));
            }
            insts.push((op, ops, b));
        }
        i += wc;
    }
    let _ = lbl_to_idx;
    let use_ok = |id: u32, ub: usize, upos: usize| -> bool {
        let Some(&(db, dpos)) = def.get(&id) else {
            return true;
        };
        if rpo_pos[ub] == usize::MAX {
            return true;
        }
        if db == ub {
            dpos < upos
        } else {
            dominates(idom, rpo_pos, db, ub)
        }
    };
    for (pos, &(op, ops, b)) in insts.iter().enumerate() {
        let ok = match op {
            OP_PHI => {
                let mut ok = true;
                for pair in ops[2..].as_chunks::<2>().0 {
                    let Some(&pb) = lbl_to_idx.get(&pair[1]) else {
                        return Err("OpPhi parent with unknown label".to_string());
                    };
                    if let Some(&(db, _)) = def.get(&pair[0])
                        && rpo_pos[pb] != usize::MAX
                        && !dominates(idom, rpo_pos, db, pb)
                    {
                        ok = false;
                    }
                }
                ok
            }
            OP_LOAD | OP_CONVERT_F_TO_U | OP_CONVERT_F_TO_S | OP_CONVERT_S_TO_F
            | OP_CONVERT_U_TO_F | OP_U_CONVERT | OP_BITCAST | OP_F_NEGATE | OP_COMPOSITE_EXTRACT
                if ops.len() >= 3 =>
            {
                use_ok(ops[2], b, pos)
            }
            OP_STORE if ops.len() >= 2 => use_ok(ops[0], b, pos) && use_ok(ops[1], b, pos),
            OP_BRANCH_CONDITIONAL if !ops.is_empty() => use_ok(ops[0], b, pos),
            OP_ACCESS_CHAIN | OP_COMPOSITE_CONSTRUCT if ops.len() >= 3 => {
                ops[2..].iter().all(|&id| use_ok(id, b, pos))
            }
            OP_I_ADD | OP_F_ADD | OP_I_SUB | OP_F_SUB | OP_I_MUL | OP_F_MUL | OP_F_DIV
            | OP_SELECT | OP_I_EQUAL | OP_I_NOT_EQUAL | OP_U_GREATER_THAN | OP_S_GREATER_THAN
            | OP_U_GREATER_THAN_EQUAL | OP_S_GREATER_THAN_EQUAL | OP_U_LESS_THAN
            | OP_S_LESS_THAN | OP_LOGICAL_AND
                if ops.len() >= 3 =>
            {
                ops[2..].iter().all(|&id| use_ok(id, b, pos))
            }
            _ => true,
        };
        if !ok {
            return Err(format!("SSA: a use in block {b} not dominated by its definition (op {op})"));
        }
    }
    Ok(())
}
