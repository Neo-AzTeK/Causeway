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
const OP_COMPOSITE_EXTRACT: u16 = 81;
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
const OP_BIT_FIELD_U_EXTRACT: u16 = 203;
const OP_CONTROL_BARRIER: u16 = 224;
const OP_ATOMIC_EXCHANGE: u16 = 229;
const OP_ATOMIC_I_ADD: u16 = 234;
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
const OP_LABEL: u16 = 248;
const OP_BRANCH: u16 = 249;
const OP_BRANCH_CONDITIONAL: u16 = 250;
const OP_RETURN: u16 = 253;

// Capabilities.
const CAP_SHADER: u32 = 1;
const CAP_INT64: u32 = 11;
const CAP_PHYSICAL_STORAGE_BUFFER_ADDRESSES: u32 = 5347;

// Addressing / Memory models.
const ADDR_PHYSICAL_STORAGE_BUFFER_64: u32 = 5348;
const MEM_GLSL450: u32 = 1;

// Execution models / modes.
const EXEC_GLCOMPUTE: u32 = 5;
const MODE_LOCAL_SIZE: u32 = 17;

// Storage classes.
const SC_INPUT: u32 = 1;
const SC_WORKGROUP: u32 = 4;
const SC_PUSH_CONSTANT: u32 = 9;
const SC_PHYSICAL_STORAGE_BUFFER: u32 = 5349;

// Decorations.
const DEC_BLOCK: u32 = 2;
const DEC_ARRAY_STRIDE: u32 = 6;
const DEC_BUILTIN: u32 = 11;
const DEC_OFFSET: u32 = 35;

// BuiltIns.
const BUILTIN_WORKGROUP_ID: u32 = 26;
const BUILTIN_LOCAL_INVOCATION_ID: u32 = 27;

// Memory operands / scopes / semantics.
const MEM_OP_ALIGNED: u32 = 0x2;
const SCOPE_DEVICE: u32 = 1;
const SCOPE_WORKGROUP: u32 = 2;
const SEM_NONE: u32 = 0x0;
const SEM_ACQ_REL_WORKGROUP: u32 = 0x0008 | 0x0100;

// GLSL.std.450 opcodes.
const GLSL_FABS: u32 = 4;
const GLSL_FLOOR: u32 = 8;
const GLSL_FRACT: u32 = 10;
const GLSL_SQRT: u32 = 31;
const GLSL_INVERSE_SQRT: u32 = 32;
const GLSL_FMIN: u32 = 37;
const GLSL_UMIN: u32 = 38;
const GLSL_SMIN: u32 = 39;
const GLSL_FMAX: u32 = 40;
const GLSL_UMAX: u32 = 41;
const GLSL_SMAX: u32 = 42;
const GLSL_FMA: u32 = 50;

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
}

fn analyze_cfg_merges(program: &Program) -> CfgMerges {
    let n = program.blocks.len();
    let mut loops = HashMap::new();
    let mut selections = HashMap::new();
    if n <= 1 {
        return CfgMerges { loops, selections };
    }

    // Identify natural loop headers: block `h` has a predecessor `p >= h`.
    for (h, blk) in program.blocks.iter().enumerate() {
        let back_preds: Vec<usize> = blk.preds.iter().copied().filter(|&p| p >= h).collect();
        if !back_preds.is_empty() {
            // Find the exit block reachable from the loop header's branch.
            let continue_blk = back_preds[0];
            if let Exit::Branch { taken, not_taken } = blk.exit {
                let merge = if taken > continue_blk {
                    taken
                } else if not_taken > continue_blk {
                    not_taken
                } else {
                    taken.max(not_taken)
                };
                if merge != h {
                    loops.insert(h, (merge, continue_blk));
                }
            }
        }
    }

    // Identify selection headers: conditional branch blocks that are not loop headers.
    for (bi, blk) in program.blocks.iter().enumerate() {
        if loops.contains_key(&bi) {
            continue;
        }
        if let Exit::Branch { taken, not_taken } = blk.exit {
            // Compute sets reachable from `taken` and `not_taken` without going backwards.
            let reach = |start: usize| -> HashSet<usize> {
                let mut seen = HashSet::new();
                let mut stack = vec![start];
                while let Some(cur) = stack.pop() {
                    if seen.insert(cur) {
                        for succ in program.blocks[cur].exit.successors() {
                            if succ > cur {
                                stack.push(succ);
                            }
                        }
                    }
                }
                seen
            };
            let rt = reach(taken);
            let rf = reach(not_taken);
            if let Some(merge) = rt.intersection(&rf).copied().min() {
                selections.insert(bi, merge);
            }
        }
    }
    CfgMerges { loops, selections }
}

/// Emits a GFX10 compute [`Program`] directly to SPIR-V 1.5 using
/// `PhysicalStorageBuffer64` for 64-bit memory accesses and push constants
/// `[u32; 16]` for user SGPRs `s0..s15`.
///
/// Entry convention:
/// - `s0..s15`: push constants (e.g., 64-bit buffer device addresses in pairs).
/// - `v0..v2`: `LocalInvocationId.xyz`.
/// - `s16..s18`: `WorkgroupId.xyz` (if read as entry inputs).
pub fn emit_compute_bda(program: &Program, local_size: [u32; 3]) -> Result<SpirvShader, ShaderError> {
    if program.blocks.is_empty() {
        return Err(ShaderError::Unsupported { offset: 0, what: "empty program" });
    }
    const PUSH_DWORDS: u32 = 16;
    const LDS_DWORDS: u32 = 16384; // 64 KiB workgroup LDS

    let uses_lds = program
        .blocks
        .iter()
        .any(|blk| blk.insts.iter().any(|i| matches!(i.fields, Fields::Ds { .. })));

    let mut b = SpirvBuilder::new();
    let t_void = b.t_void();
    let t_bool = b.t_bool();
    let t_u32 = b.t_u32();
    let t_i32 = b.t_i32();
    let t_u64 = b.t_u64();
    let t_f32 = b.t_f32();
    let t_v3u32 = b.t_v3u32();
    let t_ptr_bda_u32 = b.t_ptr_bda_u32();
    let glsl_ext = b.glsl_ext.unwrap();

    // Push constant struct { uint data[16]; }
    let c_push_len = b.c_u32(PUSH_DWORDS);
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

    // Built-in inputs: LocalInvocationId, WorkgroupId.
    let t_ptr_in_v3 = b.alloc_id();
    push_inst(&mut b.types_consts, OP_TYPE_POINTER, &[t_ptr_in_v3, SC_INPUT, t_v3u32]);
    let v_lid = b.alloc_id();
    push_inst(&mut b.globals, OP_VARIABLE, &[t_ptr_in_v3, v_lid, SC_INPUT]);
    push_inst(&mut b.decorations, OP_DECORATE, &[v_lid, DEC_BUILTIN, BUILTIN_LOCAL_INVOCATION_ID]);
    let v_wgid = b.alloc_id();
    push_inst(&mut b.globals, OP_VARIABLE, &[t_ptr_in_v3, v_wgid, SC_INPUT]);
    push_inst(&mut b.decorations, OP_DECORATE, &[v_wgid, DEC_BUILTIN, BUILTIN_WORKGROUP_ID]);

    // Main function signature.
    let t_fn = b.alloc_id();
    push_inst(&mut b.types_consts, OP_TYPE_FUNCTION, &[t_fn, t_void]);
    let fn_main = b.alloc_id();

    let mut ep_ops = vec![EXEC_GLCOMPUTE, fn_main];
    ep_ops.extend(encode_string("main"));
    ep_ops.push(v_push);
    ep_ops.push(v_lid);
    ep_ops.push(v_wgid);
    if let Some((v_lds, _)) = lds_info {
        ep_ops.push(v_lds);
    }
    push_inst(&mut b.entry_points, OP_ENTRY_POINT, &ep_ops);
    push_inst(&mut b.exec_modes, OP_EXECUTION_MODE, &[fn_main, MODE_LOCAL_SIZE, local_size[0], local_size[1], local_size[2]]);

    // Pre-allocate SPIR-V labels: an entry prelude label + one per IR block.
    // Using a dedicated prelude label ensures block 0 can be a loop header
    // with incoming edges (SPIR-V forbids branching back to the function's
    // entry block!).
    let prelude_label = b.alloc_id();
    let block_labels: Vec<u32> = (0..program.blocks.len()).map(|_| b.alloc_id()).collect();
    let merges = analyze_cfg_merges(program);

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
    let c_scope_dev = b.c_u32(SCOPE_DEVICE);
    let c_scope_wg = b.c_u32(SCOPE_WORKGROUP);
    let c_sem_none = b.c_u32(SEM_NONE);
    let c_sem_wg = b.c_u32(SEM_ACQ_REL_WORKGROUP);

    let lid_vec = b.alloc_id();
    push_inst(&mut b.functions, OP_LOAD, &[t_v3u32, lid_vec, v_lid]);
    let wgid_vec = b.alloc_id();
    push_inst(&mut b.functions, OP_LOAD, &[t_v3u32, wgid_vec, v_wgid]);

    for &(reg, val) in &program.inputs {
        let spv_id = match reg {
            Reg::S(idx) if u32::from(idx) < PUSH_DWORDS => {
                let c_i = b.c_u32(u32::from(idx));
                let ptr = b.alloc_id();
                push_inst(&mut b.functions, OP_ACCESS_CHAIN, &[t_ptr_push_u32, ptr, v_push, c_zero, c_i]);
                let loaded = b.alloc_id();
                push_inst(&mut b.functions, OP_LOAD, &[t_u32, loaded, ptr]);
                loaded
            }
            Reg::S(idx @ 16..=18) => {
                let comp = b.alloc_id();
                push_inst(&mut b.functions, OP_COMPOSITE_EXTRACT, &[t_u32, comp, wgid_vec, u32::from(idx - 16)]);
                comp
            }
            Reg::V(idx @ 0..=2) => {
                let comp = b.alloc_id();
                push_inst(&mut b.functions, OP_COMPOSITE_EXTRACT, &[t_u32, comp, lid_vec, u32::from(idx)]);
                comp
            }
            Reg::Scc => {
                bool_vals.insert(val);
                let id = b.alloc_id();
                push_inst(&mut b.functions, OP_I_NOT_EQUAL, &[t_bool, id, c_zero, c_zero]);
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
    let mut block_bodies: Vec<(u32, Vec<PhiSlot>, Vec<u32>)> = Vec::with_capacity(program.blocks.len());

    let read_op = |b: &mut SpirvBuilder, vals: &HashMap<Value, u32>, inst: &crate::ir::Inst, op: Operand, dword: u8| -> u32 {
        match op {
            Operand::Scalar { code, .. } => inst
                .read(Reg::S(code.saturating_add(dword)))
                .and_then(|v| vals.get(&v).copied())
                .unwrap_or_else(|| b.c_u32(0)),
            Operand::Vector { reg, .. } => inst
                .read(Reg::V(reg.saturating_add(dword)))
                .and_then(|v| vals.get(&v).copied())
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

    let bda_load_u32 = |b: &mut SpirvBuilder, body: &mut Vec<u32>, addr: u32| -> u32 {
        let ptr = b.alloc_id();
        push_inst(body, OP_CONVERT_U_TO_PTR, &[t_ptr_bda_u32, ptr, addr]);
        let out = b.alloc_id();
        push_inst(body, OP_LOAD, &[t_u32, out, ptr, MEM_OP_ALIGNED, 4]);
        out
    };

    let bda_store_u32 = |b: &mut SpirvBuilder, body: &mut Vec<u32>, addr: u32, val: u32| {
        let ptr = b.alloc_id();
        push_inst(body, OP_CONVERT_U_TO_PTR, &[t_ptr_bda_u32, ptr, addr]);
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

    for (bi, blk) in program.blocks.iter().enumerate() {
        let mut phis = Vec::new();
        for phi in &blk.phis {
            // Skip EXEC/M0 phis (not materialized as lane values).
            if matches!(phi.reg, Reg::S(EXEC) | Reg::S(127) | Reg::S(124)) {
                continue;
            }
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
        let mut branch_cond: Option<u32> = None;

        for inst in &blk.insts {
            let name = inst.name();
            match &inst.fields {
                Fields::Sopp { .. } => match name {
                    "s_endpgm" | "s_endpgm_saved" | "s_endpgm_ordered_ps_done" | "s_branch" => {}
                    "s_barrier" => {
                        push_inst(&mut body, OP_CONTROL_BARRIER, &[c_scope_wg, c_scope_wg, c_sem_wg]);
                    }
                    "s_cbranch_scc0" | "s_cbranch_scc1" => {
                        let scc = inst
                            .read(Reg::Scc)
                            .and_then(|v| vals.get(&v).copied())
                            .unwrap_or_else(|| {
                                let id = b.alloc_id();
                                push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, id, c_zero, c_zero]);
                                id
                            });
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
                        "s_and_b32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_BITWISE_AND, &[t_u32, id, s0, s1]);
                            if let Some(scc) = inst.writes.iter().find(|w| w.0 == Reg::Scc).map(|w| w.1) {
                                let c = b.alloc_id();
                                push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, c, id, c_zero]);
                                vals.insert(scc, c);
                                bool_vals.insert(scc);
                            }
                            id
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
                            let cond = inst
                                .read(Reg::Scc)
                                .and_then(|v| vals.get(&v).copied())
                                .ok_or(ShaderError::Unsupported { offset: inst.machine.offset, what: "s_cselect without scc" })?;
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_SELECT, &[t_u32, id, cond, s0, s1]);
                            id
                        }
                        _ => {
                            return Err(ShaderError::Unsupported {
                                offset: inst.machine.offset,
                                what: "unsupported SALU opcode in SPIR-V emitter",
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
                    let shi = read_op(&mut b, &vals, inst, *base, 1);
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
                        "s_load_dword" => 1,
                        "s_load_dwordx2" => 2,
                        "s_load_dwordx4" => 4,
                        "s_load_dwordx8" => 8,
                        "s_load_dwordx16" => 16,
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
                        "ds_read2_b32" => {
                            for (k, off) in [u32::from(*offset0) * 4, u32::from(*offset1) * 4].into_iter().enumerate() {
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
                        "ds_write2_b32" => {
                            for (k, off) in [u32::from(*offset0) * 4, u32::from(*offset1) * 4].into_iter().enumerate() {
                                let p = lds_ptr(&mut b, &mut body, off);
                                let val = data.get(k).map(|&d| read_op(&mut b, &vals, inst, d, 0)).unwrap_or(c_zero);
                                push_inst(&mut body, OP_STORE, &[p, val]);
                            }
                        }
                        _ => {
                            return Err(ShaderError::Unsupported {
                                offset: inst.machine.offset,
                                what: "unsupported DS/LDS opcode in SPIR-V emitter",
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
                        }
                        continue;
                    }

                    let res = match name {
                        "v_mov_b32" => s0,
                        "v_add_nc_u32" | "v_add_co_u32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_I_ADD, &[t_u32, id, s0, s1]);
                            id
                        }
                        "v_sub_nc_u32" | "v_sub_co_u32" => {
                            let id = b.alloc_id();
                            push_inst(&mut body, OP_I_SUB, &[t_u32, id, s0, s1]);
                            id
                        }
                        "v_subrev_nc_u32" => {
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
                        "v_sqrt_f32" | "v_rsq_f32" | "v_floor_f32" | "v_fract_f32" => {
                            let a = to_f32(&mut b, &mut body, s0);
                            let op = match name {
                                "v_sqrt_f32" => GLSL_SQRT,
                                "v_rsq_f32" => GLSL_INVERSE_SQRT,
                                "v_floor_f32" => GLSL_FLOOR,
                                _ => GLSL_FRACT,
                            };
                            let f = b.alloc_id();
                            push_inst(&mut body, OP_EXT_INST, &[t_f32, f, glsl_ext, op, a]);
                            to_u32(&mut b, &mut body, f)
                        }
                        "v_rcp_f32" => {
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
                                what: "unsupported VALU opcode in SPIR-V emitter",
                            });
                        }
                    };
                    if let Some(Operand::Vector { reg, .. }) = v.dst
                        && let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::V(reg)).map(|w| w.1)
                    {
                        vals.insert(w, res);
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
                        let atomic_op = match name {
                            "global_atomic_add" | "flat_atomic_add" => OP_ATOMIC_I_ADD,
                            "global_atomic_swap" | "flat_atomic_swap" => OP_ATOMIC_EXCHANGE,
                            "global_atomic_umin" | "flat_atomic_umin" => OP_ATOMIC_U_MIN,
                            "global_atomic_umax" | "flat_atomic_umax" => OP_ATOMIC_U_MAX,
                            "global_atomic_smin" | "flat_atomic_smin" => OP_ATOMIC_S_MIN,
                            "global_atomic_smax" | "flat_atomic_smax" => OP_ATOMIC_S_MAX,
                            "global_atomic_and" | "flat_atomic_and" => OP_ATOMIC_AND,
                            "global_atomic_or" | "flat_atomic_or" => OP_ATOMIC_OR,
                            "global_atomic_xor" | "flat_atomic_xor" => OP_ATOMIC_XOR,
                            _ => {
                                return Err(ShaderError::Unsupported {
                                    offset: inst.machine.offset,
                                    what: "unsupported global/flat atomic opcode in SPIR-V emitter",
                                });
                            }
                        };
                        let val = data.map(|d| read_op(&mut b, &vals, inst, d, 0)).unwrap_or(c_zero);
                        let ptr = b.alloc_id();
                        push_inst(&mut body, OP_CONVERT_U_TO_PTR, &[t_ptr_bda_u32, ptr, full_addr]);
                        let old = b.alloc_id();
                        push_inst(&mut body, atomic_op, &[t_u32, old, ptr, c_scope_dev, c_sem_none, val]);
                        if let Some(Operand::Vector { reg, .. }) = *dst
                            && let Some(w) = inst.writes.iter().find(|w| w.0 == Reg::V(reg)).map(|w| w.1)
                        {
                            vals.insert(w, old);
                        }
                        continue;
                    }

                    let dwords: u8 = match name {
                        "global_load_dword" | "flat_load_dword" | "global_store_dword" | "flat_store_dword" => 1,
                        "global_load_dwordx2" | "flat_load_dwordx2" | "global_store_dwordx2" | "flat_store_dwordx2" => 2,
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
                _ => {
                    return Err(ShaderError::Unsupported {
                        offset: inst.machine.offset,
                        what: "unsupported instruction class in direct SPIR-V emitter",
                    });
                }
            }
        }

        // Emit structured merge + block terminator.
        match blk.exit {
            Exit::Jump(target) => {
                push_inst(&mut body, OP_BRANCH, &[block_labels[target]]);
            }
            Exit::Branch { taken, not_taken } => {
                if let Some(&(merge, cont)) = merges.loops.get(&bi) {
                    push_inst(&mut body, OP_LOOP_MERGE, &[block_labels[merge], block_labels[cont], 0]);
                } else if let Some(&merge) = merges.selections.get(&bi) {
                    push_inst(&mut body, OP_SELECTION_MERGE, &[block_labels[merge], 0]);
                }
                let cond = branch_cond.unwrap_or_else(|| {
                    let c = b.alloc_id();
                    push_inst(&mut body, OP_I_NOT_EQUAL, &[t_bool, c, c_zero, c_zero]);
                    c
                });
                push_inst(&mut body, OP_BRANCH_CONDITIONAL, &[cond, block_labels[taken], block_labels[not_taken]]);
            }
            Exit::End | Exit::Indirect => {
                push_inst(&mut body, OP_RETURN, &[]);
            }
        }

        block_bodies.push((block_labels[bi], phis, body));
    }

    // Assemble blocks with resolved Phi incoming operands.
    for (bi, (label, phis, body)) in block_bodies.into_iter().enumerate() {
        push_inst(&mut b.functions, OP_LABEL, &[label]);
        for phi in phis {
            let mut ops = vec![phi.result_ty, phi.result_id];
            // Block 0 also has the synthetic `prelude_label` predecessor for
            // initial inputs if it is a loop header.
            if bi == 0
                && let Some(&(_, init_val)) = program.inputs.iter().find(|&&(r, _)| r == phi.reg)
                && let Some(&spv_in) = vals.get(&init_val)
            {
                ops.push(spv_in);
                ops.push(prelude_label);
            }
            for (&pred, &arg) in phi.preds.iter().zip(&phi.args) {
                let spv_val = vals.get(&arg).copied().unwrap_or(c_zero);
                ops.push(spv_val);
                ops.push(block_labels[pred]);
            }
            push_inst(&mut b.functions, OP_PHI, &ops);
        }
        b.functions.extend_from_slice(&body);
    }

    push_inst(&mut b.functions, OP_FUNCTION_END, &[]);

    Ok(SpirvShader {
        words: b.finish(),
        local_size,
        push_constant_dwords: PUSH_DWORDS,
        required_subgroup_size: if program.wave64 { Some(64) } else { Some(32) },
    })
}
