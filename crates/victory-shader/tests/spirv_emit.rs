// Hex groupings follow the instruction-word fields; `x << 0`/`| 0` keep the layout columns aligned.
#![allow(clippy::unusual_byte_groupings, clippy::identity_op)]

use std::io::Write;
use std::process::{Command, Stdio};

use victory_shader::emit::spirv::emit_compute_bda;
use victory_shader::{gfx10, ir};

fn validate_spirv(bytes: &[u8]) {
    // `cargo xtask spirv-val` collects the modules the tests emit.
    if let Some(dir) = std::env::var_os("VICTORY_SPIRV_OUT") {
        let dir = std::path::PathBuf::from(dir);
        let _ = std::fs::create_dir_all(&dir);
        let name = std::thread::current().name().unwrap_or("test").replace("::", "-");
        let n = std::fs::read_dir(&dir).map_or(0, |d| d.count());
        let _ = std::fs::write(dir.join(format!("{name}-{n}.spv")), bytes);
    }
    let mut child = Command::new("spirv-val")
        .args(["--target-env", "vulkan1.3", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spirv-val must be available");
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "spirv-val failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn direct_spirv_compute_bda_validates_with_spirv_val() {
    // GFX10 compute shader:
    //   v_lshlrev_b32 v1, 2, v0              (byte offset = tid * 4)
    //   global_load_dword v2, v1, s[0:1]     (v2 = *(u32*)(s[0:1] + v1))
    //   v_add_nc_u32 v2, 1, v2               (v2 = v2 + 1)
    //   global_store_dword v1, v2, s[2:3]    (*(u32*)(s[2:3] + v1) = v2)
    //   s_endpgm
    let words: &[u32] = &[
        (0x1a << 25) | (1 << 17) | (0 << 9) | 130,
        (0b110111 << 26) | (0x0c << 18) | (2 << 14),
        (2 << 24) | (0 << 16) | 1,
        (0x25 << 25) | (2 << 17) | (2 << 9) | 129,
        (0b110111 << 26) | (0x1c << 18) | (2 << 14),
        (2 << 16) | (2 << 8) | 1,
        (0b1011_1111_1 << 23) | (0x01 << 16),
    ];
    let mut code = Vec::with_capacity(words.len() * 4);
    for &w in words {
        code.extend_from_slice(&w.to_le_bytes());
    }
    let decoded = gfx10::decode(&code).expect("valid GFX10 code");
    assert_eq!(decoded[0].name(), Some("v_lshlrev_b32"));
    assert_eq!(decoded[1].name(), Some("global_load_dword"));
    assert_eq!(decoded[2].name(), Some("v_add_nc_u32"));
    assert_eq!(decoded[3].name(), Some("global_store_dword"));
    assert_eq!(decoded[4].name(), Some("s_endpgm"));

    let prog = ir::build(&code, false, 16).expect("valid SSA IR");
    let spv = emit_compute_bda(&prog, [64, 1, 1]).expect("direct SPIR-V emission");
    assert_eq!(spv.words[0], 0x0723_0203);
    validate_spirv(&spv.as_bytes());
}

#[test]
fn direct_spirv_loop_smem_lds_and_atomic_validates_with_spirv_val() {
    // GFX10 compute shader exercising SMEM, loop + Phi, LDS + barrier, global
    // store, and global atomic add:
    //   0: s_load_dword s6, s[4:5], 0x0          (count = *(u32*)s[4:5], 2 dwords)
    //   2: v_mov_b32 v2, 0                       (acc = 0, 1 dword)
    //   loop (dword 3):
    //   3: v_add_nc_u32 v2, v0, v2               (acc += tid, 1 dword)
    //   4: s_sub_u32 s6, s6, 1                   (count -= 1, 1 dword)
    //   5: s_cmp_gt_u32 s6, 0                    (scc = count > 0, 1 dword)
    //   6: s_cbranch_scc1 -4                     (jump back to dword 3, 1 dword)
    //   7: v_lshlrev_b32 v1, 2, v0               (byte_off = tid * 4, 1 dword)
    //   8: ds_write_b32 v1, v2                   (lds[tid] = acc, 2 dwords)
    //  10: s_barrier                             (1 dword)
    //  11: ds_read_b32 v3, v1                    (v3 = lds[tid], 2 dwords)
    //  13: global_store_dword v1, v3, s[0:1]     (dst[tid] = v3, 2 dwords)
    //  15: v_mov_b32 v4, 0                       (zero offset, 1 dword)
    //  16: global_atomic_add v4, v3, s[2:3]      (atomicAdd(counter, v3), 2 dwords)
    //  18: s_endpgm                              (1 dword)
    let words: &[u32] = &[
        // 0: SMEM s_load_dword (op 0x00): sdata=s6, sbase=s4>>1=2, soffset=NULL(125), offset=0
        (0b111101 << 26) | (0x00 << 18) | (6 << 6) | 2,
        125 << 25,
        // 2: VOP1 v_mov_b32 (op 0x01): vdst=v2, src0=const 0 (128)
        (0b0111111 << 25) | (2 << 17) | (0x01 << 9) | 128,
        // 3: VOP2 v_add_nc_u32 (op 0x25): vdst=v2, src0=v0(256), vsrc1=v2
        (0x25 << 25) | (2 << 17) | (2 << 9) | 256,
        // 4: SOP2 s_sub_u32 (op 0x01): sdst=s6, ssrc0=s6, ssrc1=const 1 (129)
        (0b10 << 30) | (0x01 << 23) | (6 << 16) | (129 << 8) | 6,
        // 5: SOPC s_cmp_gt_u32 (op 0x08): ssrc0=s6, ssrc1=const 0 (128)
        (0b1011_1111_0 << 23) | (0x08 << 16) | (128 << 8) | 6,
        // 6: SOPP s_cbranch_scc1 (op 0x05): simm16 = -4 (0xfffc) -> dword 3
        (0b1011_1111_1 << 23) | (0x05 << 16) | 0xfffc,
        // 7: VOP2 v_lshlrev_b32 (op 0x1a): vdst=v1, src0=const 2 (130), vsrc1=v0
        (0x1a << 25) | (1 << 17) | (0 << 9) | 130,
        // 8: DS ds_write_b32 (op 0x0d): addr=v1, data0=v2
        (0b110110 << 26) | (0x0d << 18),
        (2 << 8) | 1,
        // 10: SOPP s_barrier (op 0x0a)
        (0b1011_1111_1 << 23) | (0x0a << 16),
        // 11: DS ds_read_b32 (op 0x36): vdst=v3, addr=v1
        (0b110110 << 26) | (0x36 << 18),
        (3 << 24) | 1,
        // 13: GLOBAL global_store_dword (op 0x1c, seg=2): vaddr=v1, vdata=v3, saddr=s0
        (0b110111 << 26) | (0x1c << 18) | (2 << 14),
        (0 << 16) | (3 << 8) | 1,
        // 15: VOP1 v_mov_b32 (op 0x01): vdst=v4, src0=const 0 (128)
        (0b0111111 << 25) | (4 << 17) | (0x01 << 9) | 128,
        // 16: GLOBAL global_atomic_add (op 0x32, seg=2): vaddr=v4, vdata=v3, saddr=s2
        (0b110111 << 26) | (0x32 << 18) | (2 << 14),
        (2 << 16) | (3 << 8) | 4,
        // 18: SOPP s_endpgm (op 0x01)
        (0b1011_1111_1 << 23) | (0x01 << 16),
    ];
    let mut code = Vec::with_capacity(words.len() * 4);
    for &w in words {
        code.extend_from_slice(&w.to_le_bytes());
    }
    let decoded = gfx10::decode(&code).expect("valid GFX10 loop+SMEM+LDS+atomic code");
    let names: Vec<_> = decoded.iter().filter_map(|i| i.name()).collect();
    assert_eq!(
        names,
        vec![
            "s_load_dword",
            "v_mov_b32",
            "v_add_nc_u32",
            "s_sub_u32",
            "s_cmp_gt_u32",
            "s_cbranch_scc1",
            "v_lshlrev_b32",
            "ds_write_b32",
            "s_barrier",
            "ds_read_b32",
            "global_store_dword",
            "v_mov_b32",
            "global_atomic_add",
            "s_endpgm",
        ]
    );

    let prog = ir::build(&code, true, 16).expect("valid wave64 SSA IR");
    assert_eq!(prog.blocks.len(), 3, "entry, loop body, exit");
    let spv = emit_compute_bda(&prog, [64, 1, 1]).expect("direct SPIR-V emission");
    assert_eq!(spv.required_subgroup_size, Some(64));
    validate_spirv(&spv.as_bytes());
}

#[test]
fn direct_spirv_extended_compute_opcodes_validate_with_spirv_val() {
    let words: &[u32] = &[
        (0b10 << 30) | (0x0f << 23) | (4 << 16) | (2 << 8) | 0, // s_and_b64 s[4:5], s[0:1], s[2:3]
        (0b10 << 30) | (0x2f << 23) | (6 << 16) | (1 << 8) | 0, // s_lshl2_add_u32 s6, s0, s1
        (0b10 << 30) | (0x35 << 23) | (7 << 16) | (1 << 8) | 0, // s_mul_hi_u32 s7, s0, s1
        0b1011_1111_1 << 23,                                   // s_nop 0
        (0x0b << 25) | (1 << 17) | (256 << 9) | 0,             // v_mul_u32_u24 v1, s0, v0
        (0x2b << 25) | (1 << 17) | (256 << 9) | 129,           // v_fmac_f32 v1, 1, v0
        (0b0111111 << 25) | (8 << 17) | (0x02 << 9) | 257,     // v_readfirstlane_b32 s8, v1
        (0b1011_1111_1 << 23) | (0x01 << 16),                  // s_endpgm
    ];
    let mut code = Vec::with_capacity(words.len() * 4);
    for &w in words {
        code.extend_from_slice(&w.to_le_bytes());
    }
    let decoded = gfx10::decode(&code).expect("valid GFX10 extended compute opcodes");
    let names: Vec<_> = decoded.iter().filter_map(|i| i.name()).collect();
    assert_eq!(
        names,
        vec![
            "s_and_b64",
            "s_lshl2_add_u32",
            "s_mul_hi_u32",
            "s_nop",
            "v_mul_u32_u24",
            "v_fmac_f32",
            "v_readfirstlane_b32",
            "s_endpgm",
        ]
    );
    let prog = ir::build(&code, true, 16).expect("valid wave64 SSA IR");
    let spv = emit_compute_bda(&prog, [64, 1, 1]).expect("direct SPIR-V emission");
    validate_spirv(&spv.as_bytes());
}

#[test]
fn direct_spirv_vertex_and_pixel_validate_with_spirv_val() {
    use victory_shader::emit::spirv::{emit_pixel_bda, emit_vertex_bda};

    // Vertex: v_cvt_f32_u32 v1, v0; exp pos0, v1, v1, v1, v1 done; s_endpgm
    let vs_words: &[u32] = &[
        (0b0111111 << 25) | (1 << 17) | (0x06 << 9) | 256,           // v_cvt_f32_u32 v1, v0
        (0b111110 << 26) | (1 << 11) | (12 << 4) | 0xf,              // exp pos0, done, en=0xf
        (1 << 24) | (1 << 16) | (1 << 8) | 1,                        // v1, v1, v1, v1
        (0b1011_1111_1 << 23) | (0x01 << 16),                        // s_endpgm
    ];
    let mut vs_code = Vec::with_capacity(vs_words.len() * 4);
    for &w in vs_words {
        vs_code.extend_from_slice(&w.to_le_bytes());
    }
    let vs_prog = ir::build(&vs_code, true, 8).expect("valid VS IR");
    let vs_spv = emit_vertex_bda(&vs_prog).expect("direct VS SPIR-V");
    validate_spirv(&vs_spv.as_bytes());

    // Pixel: v_mov_b32 v0, 1.0; exp mrt0, v0, v0, v0, v0 done; s_endpgm
    let ps_words: &[u32] = &[
        (0b0111111 << 25) | (0 << 17) | (0x01 << 9) | 242,           // v_mov_b32 v0, 1.0
        (0b111110 << 26) | (1 << 11) | (0 << 4) | 0xf,               // exp mrt0, done, en=0xf
        0,                                                           // v0, v0, v0, v0
        (0b1011_1111_1 << 23) | (0x01 << 16),                        // s_endpgm
    ];
    let mut ps_code = Vec::with_capacity(ps_words.len() * 4);
    for &w in ps_words {
        ps_code.extend_from_slice(&w.to_le_bytes());
    }
    let ps_prog = ir::build(&ps_code, true, 8).expect("valid PS IR");
    let ps_spv = emit_pixel_bda(&ps_prog).expect("direct PS SPIR-V");
    validate_spirv(&ps_spv.as_bytes());
}

/// The shape of the first compute program the title binds under the Vulkan
/// backend (run vkr-2, frame 120; built from its block graph, not its
/// bytes): a do-while loop whose body is an `if`, the `if`'s merge block
/// also the block that branches back. The structurizer gives the loop a
/// latch block (the continue target); the merge block then heads a
/// selection, and the latch's back-edge was taken for an exit from that
/// selection: "unstructured SPIR-V CFG", though `spirv-val` accepts the
/// module.
///   0: v_mov_b32 v2, 0                (acc = 0)
///   loop (dword 1):
///   1: s_cmp_eq_u32 s6, s7
///   2: s_cbranch_scc1 +1              (skip the body -> dword 4)
///   3: v_add_nc_u32 v2, v0, v2        (body: acc += tid)
///   4: s_sub_u32 s6, s6, 1            (merge of the if, and the latch)
///   5: s_cmp_gt_u32 s6, 0
///   6: s_cbranch_scc1 -6              (back to dword 1)
///   7: v_lshlrev_b32 v1, 2, v0
///   8: global_store_dword v1, v2, s[0:1]
///  10: s_endpgm
#[test]
fn direct_spirv_loop_whose_if_merge_is_the_latch_validates_with_spirv_val() {
    let words: &[u32] = &[
        (0b0111111 << 25) | (2 << 17) | (0x01 << 9) | 128,
        // SOPC s_cmp_eq_u32 (op 0x06): ssrc0=s6, ssrc1=s7
        (0b1011_1111_0 << 23) | (0x06 << 16) | (7 << 8) | 6,
        // SOPP s_cbranch_scc1 (op 0x05): +1 -> dword 4
        (0b1011_1111_1 << 23) | (0x05 << 16) | 1,
        (0x25 << 25) | (2 << 17) | (2 << 9) | 256,
        (0b10 << 30) | (0x01 << 23) | (6 << 16) | (129 << 8) | 6,
        (0b1011_1111_0 << 23) | (0x08 << 16) | (128 << 8) | 6,
        // -6 -> dword 1
        (0b1011_1111_1 << 23) | (0x05 << 16) | 0xfffa,
        (0x1a << 25) | (1 << 17) | (0 << 9) | 130,
        (0b110111 << 26) | (0x1c << 18) | (2 << 14),
        (0 << 16) | (2 << 8) | 1,
        (0b1011_1111_1 << 23) | (0x01 << 16),
    ];
    let mut code = Vec::with_capacity(words.len() * 4);
    for &w in words {
        code.extend_from_slice(&w.to_le_bytes());
    }
    for wave64 in [false, true] {
        let prog = ir::build(&code, wave64, 16).expect("valid SSA IR");
        let exits: Vec<_> = prog.blocks.iter().map(|b| b.exit).collect();
        assert_eq!(
            exits,
            vec![
                ir::Exit::Jump(1),
                ir::Exit::Branch { taken: 3, not_taken: 2 },
                ir::Exit::Jump(3),
                ir::Exit::Branch { taken: 1, not_taken: 4 },
                ir::Exit::End,
            ],
            "entry, loop header with the if, body, merge and latch, exit"
        );
        // What spirv-val is given whatever the in-process check says.
        let unchecked = victory_shader::emit::spirv::emit_unchecked(
            &prog,
            victory_shader::emit::spirv::SpirvStage::Compute { local_size: [64, 1, 1] },
            &[],
        )
        .expect("unchecked SPIR-V emission");
        validate_spirv(&unchecked.as_bytes());
        assert_eq!(victory_shader::emit::spirv::check_structured_cfg(&unchecked.words), Ok(()));
        let spv = emit_compute_bda(&prog, [64, 1, 1]).expect("direct SPIR-V emission");
        validate_spirv(&spv.as_bytes());
    }
}
