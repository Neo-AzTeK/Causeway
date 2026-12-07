// Shader words are written field by field (`0 << 17`, `0b0111111 << 25`)
// so each matches its encoding table.
#![allow(clippy::identity_op, clippy::unusual_byte_groupings)]

use super::*;

const RGBA8: vk::Format = vk::Format::R8G8B8A8_UNORM;

/// A Vulkan context where the run asks for the backend (`VICTORY_VULKAN=1`),
/// as title runs do: on a driver the backend fails, a test of it may end
/// the whole test process, not just fail.
fn context() -> Option<VkContext> {
    if !crate::switch::on("VICTORY_VULKAN") {
        eprintln!("skipped: VICTORY_VULKAN=1 not set");
        return None;
    }
    VkContext::new()
}

#[test]
fn native_vulkan_dispatches_direct_spirv_bda_shader() {
    let Some(ctx) = context() else {
        return; // no native Vulkan 1.3+ GPU here
    };
    assert!(ctx.caps.buffer_device_address);

    // Compile GFX10 `dst[tid] = src[tid] + 1` straight to SPIR-V 1.5 (zero DXIL).
    let gfx10_words: &[u32] = &[
        (0x1a << 25) | (1 << 17) | (0 << 9) | 130,
        (0b110111 << 26) | (0x0c << 18) | (2 << 14),
        (2 << 24) | (0 << 16) | 1,
        (0x25 << 25) | (2 << 17) | (2 << 9) | 129,
        (0b110111 << 26) | (0x1c << 18) | (2 << 14),
        (2 << 16) | (2 << 8) | 1,
        (0b1011_1111_1 << 23) | (0x01 << 16),
    ];
    let mut code = Vec::with_capacity(gfx10_words.len() * 4);
    for &w in gfx10_words {
        code.extend_from_slice(&w.to_le_bytes());
    }
    let prog = victory_shader::ir::build(&code, false, 16).expect("valid SSA IR");
    let spv = victory_shader::emit::spirv::emit_compute_bda(&prog, [64, 1, 1]).expect("valid SPIR-V");

    let src = ctx.alloc_host_bda_buffer(256).expect("src BDA buffer");
    let dst = ctx.alloc_host_bda_buffer(256).expect("dst BDA buffer");
    let input: Vec<u32> = (0..64).map(|i| 100 + i).collect();
    let input_bytes: Vec<u8> = input.iter().flat_map(|x| x.to_le_bytes()).collect();
    assert!(ctx.write_buffer(&src, &input_bytes));
    assert!(ctx.write_buffer(&dst, &[0u8; 256]));

    let mut push = [0u32; 16];
    push[0] = src.bda as u32;
    push[1] = (src.bda >> 32) as u32;
    push[2] = dst.bda as u32;
    push[3] = (dst.bda >> 32) as u32;

    assert!(ctx.dispatch_spirv_bda(&spv.words, &push, [1, 1, 1]));

    let mut out_bytes = [0u8; 256];
    assert!(ctx.read_buffer(&dst, &mut out_bytes));
    for i in 0..64 {
        let got = u32::from_le_bytes(out_bytes[i * 4..i * 4 + 4].try_into().unwrap());
        assert_eq!(got, 101 + i as u32, "lane {i} mismatch");
    }
    ctx.free_buffer(src);
    ctx.free_buffer(dst);

    // Also exercise the 2^40 native Vulkan sparse buffer if supported.
    if ctx.caps.sparse_residency_buffer {
        let dummy_caps = crate::caps::reference::amd_rdna2_vkd3d();
        let sparse = VkSparseBackend::new(&ctx, &dummy_caps).expect("sparse 2^40 buffer");
        assert!(sparse.bda_base != 0);
        assert!(sparse.map_pages(8u64 << 30, 2, PageHome::DeviceVram));
        sparse.flush_mappings();
        assert!(sparse.unmap_pages(8u64 << 30, 2));
        sparse.flush_mappings();
    }
}

#[test]
fn native_vulkan_executes_wave64_loop_smem_lds_and_atomic_shader() {
    let Some(ctx) = context() else {
        return;
    };
    let words: &[u32] = &[
        (0b111101 << 26) | (0x00 << 18) | (6 << 6) | 2,
        125 << 25,
        (0b0111111 << 25) | (2 << 17) | (0x01 << 9) | 128,
        (0x25 << 25) | (2 << 17) | (2 << 9) | 256,
        (0b10 << 30) | (0x01 << 23) | (6 << 16) | (129 << 8) | 6,
        (0b1011_1111_0 << 23) | (0x08 << 16) | (128 << 8) | 6,
        (0b1011_1111_1 << 23) | (0x05 << 16) | 0xfffc,
        (0x1a << 25) | (1 << 17) | (0 << 9) | 130,
        (0b110110 << 26) | (0x0d << 18),
        (2 << 8) | 1,
        (0b1011_1111_1 << 23) | (0x0a << 16),
        (0b110110 << 26) | (0x36 << 18),
        (3 << 24) | 1,
        (0b110111 << 26) | (0x1c << 18) | (2 << 14),
        (0 << 16) | (3 << 8) | 1,
        (0b0111111 << 25) | (4 << 17) | (0x01 << 9) | 128,
        (0b110111 << 26) | (0x32 << 18) | (2 << 14),
        (2 << 16) | (3 << 8) | 4,
        (0b1011_1111_1 << 23) | (0x01 << 16),
    ];
    let mut code = Vec::with_capacity(words.len() * 4);
    for &w in words {
        code.extend_from_slice(&w.to_le_bytes());
    }
    let prog = victory_shader::ir::build(&code, true, 16).expect("valid wave64 SSA IR");
    let spv = victory_shader::emit::spirv::emit_compute_bda(&prog, [64, 1, 1]).expect("valid SPIR-V");

    let dst = ctx.alloc_host_bda_buffer(256).expect("dst BDA buffer");
    let counter = ctx.alloc_host_bda_buffer(16).expect("counter BDA buffer");
    let params = ctx.alloc_host_bda_buffer(16).expect("params BDA buffer");
    assert!(ctx.write_buffer(&dst, &[0u8; 256]));
    assert!(ctx.write_buffer(&counter, &[0u8; 16]));
    assert!(ctx.write_buffer(&params, &5u32.to_le_bytes()));

    let mut push = [0u32; 16];
    push[0] = dst.bda as u32;
    push[1] = (dst.bda >> 32) as u32;
    push[2] = counter.bda as u32;
    push[3] = (counter.bda >> 32) as u32;
    push[4] = params.bda as u32;
    push[5] = (params.bda >> 32) as u32;

    assert!(ctx.dispatch_spirv_bda_with_subgroup(&spv.words, &push, [1, 1, 1], spv.required_subgroup_size));

    let mut out_dst = [0u8; 256];
    let mut out_cnt = [0u8; 16];
    assert!(ctx.read_buffer(&dst, &mut out_dst));
    assert!(ctx.read_buffer(&counter, &mut out_cnt));
    for i in 0..64 {
        let got = u32::from_le_bytes(out_dst[i * 4..i * 4 + 4].try_into().unwrap());
        assert_eq!(got, 5 * i as u32, "lane {i} loop+LDS result mismatch");
    }
    let total = u32::from_le_bytes(out_cnt[0..4].try_into().unwrap());
    assert_eq!(total, 5 * (63 * 64 / 2), "global_atomic_add sum mismatch");

    ctx.free_buffer(dst);
    ctx.free_buffer(counter);
    ctx.free_buffer(params);
}

#[test]
fn native_vulkan_imports_host_pointer_zero_copy_bda() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};
    let Some(ctx) = context() else {
        return;
    };
    if !ctx.caps.external_memory_host {
        return;
    }
    let size = 65536u64;
    // SAFETY: a fresh 64 KiB private allocation, released below.
    let host_ptr = unsafe { VirtualAlloc(std::ptr::null(), size as usize, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
    assert!(!host_ptr.is_null());
    let imported = ctx.import_host_bda_buffer(host_ptr, size);
    if let Some(buf) = imported {
        assert_ne!(buf.bda, 0);
        ctx.free_buffer(buf);
    }
    // SAFETY: `host_ptr` came from `VirtualAlloc` above and nothing uses it any more.
    unsafe { VirtualFree(host_ptr, 0, MEM_RELEASE) };
}

#[test]
fn native_vulkan_batches_dispatches_and_allocates_descriptor_buffer() {
    let Some(ctx) = context() else {
        return;
    };
    if ctx.caps.descriptor_buffer {
        let db = ctx.alloc_descriptor_buffer(4096).expect("descriptor buffer");
        assert_ne!(db.bda, 0);
        ctx.free_buffer(db);
    }
    let words: &[u32] = &[
        (0b111101 << 26) | (0x00 << 18) | (6 << 6) | 2,
        125 << 25,
        (0b110111 << 26) | (0x32 << 18) | (2 << 14),
        (0 << 16) | (0 << 8) | 0,
        (0b1011_1111_1 << 23) | (0x01 << 16),
    ];
    let mut code = Vec::with_capacity(words.len() * 4);
    for &w in words {
        code.extend_from_slice(&w.to_le_bytes());
    }
    let prog = victory_shader::ir::build(&code, true, 8).expect("valid IR");
    let spv = victory_shader::emit::spirv::emit_compute_bda(&prog, [1, 1, 1]).expect("SPIR-V");

    let b1 = ctx.alloc_host_bda_buffer(16).expect("b1");
    let b2 = ctx.alloc_host_bda_buffer(16).expect("b2");
    assert!(ctx.write_buffer(&b1, &[0u8; 16]));
    assert!(ctx.write_buffer(&b2, &[0u8; 16]));

    let key = [0x42u8; 32];
    let mut batch = ctx.begin_batch().expect("begin_batch");
    let mut p1 = [0u32; 18];
    p1[0] = b1.bda as u32;
    p1[1] = (b1.bda >> 32) as u32;
    let mut p2 = [0u32; 18];
    p2[0] = b2.bda as u32;
    p2[1] = (b2.bda >> 32) as u32;
    assert!(batch.dispatch_bda(key, &spv.words, &p1, [1, 1, 1], spv.required_subgroup_size));
    assert!(batch.dispatch_bda(key, &spv.words, &p2, [1, 1, 1], spv.required_subgroup_size));
    assert!(batch.submit_and_wait());

    ctx.free_buffer(b1);
    ctx.free_buffer(b2);
}

#[test]
fn native_vulkan_creates_sparse_image_2d_and_graphics_pipeline() {
    let Some(ctx) = context() else {
        return;
    };
    if ctx.caps.sparse_residency_image_2d {
        let (img, reqs) = ctx.create_sparse_image_2d(1024, 1024, 1, RGBA8).expect("sparse 2D image");
        assert_ne!(img, vk::Image::null());
        assert!(reqs.size > 0);
        ctx.destroy_image(img);
    }
    let vs_words: &[u32] = &[
        (0b0111111 << 25) | (1 << 17) | (0x06 << 9) | 256,
        (0b111110 << 26) | (1 << 11) | (12 << 4) | 0xf,
        (1 << 24) | (1 << 16) | (1 << 8) | 1,
        (0b1011_1111_1 << 23) | (0x01 << 16),
    ];
    let ps_words: &[u32] = &[
        (0b0111111 << 25) | (0 << 17) | (0x01 << 9) | 242,
        (0b111110 << 26) | (1 << 11) | (0 << 4) | 0xf,
        0,
        (0b1011_1111_1 << 23) | (0x01 << 16),
    ];
    let to_bytes = |ws: &[u32]| {
        let mut out = Vec::with_capacity(ws.len() * 4);
        for &w in ws {
            out.extend_from_slice(&w.to_le_bytes());
        }
        out
    };
    let vs_prog = victory_shader::ir::build(&to_bytes(vs_words), true, 8).expect("VS IR");
    let ps_prog = victory_shader::ir::build(&to_bytes(ps_words), true, 8).expect("PS IR");
    let vs_spv = victory_shader::emit::spirv::emit_vertex_bda(&vs_prog).expect("VS SPIR-V");
    let ps_spv = victory_shader::emit::spirv::emit_pixel_bda(&ps_prog).expect("PS SPIR-V");
    let (layout, pso) = ctx
        .compile_graphics_pipeline(&vs_spv.words, &ps_spv.words, &GraphicsPipelineDesc::new(RGBA8, 32))
        .expect("dynamic rendering graphics pipeline");
    assert_ne!(layout, vk::PipelineLayout::null());
    assert_ne!(pso, vk::Pipeline::null());
    ctx.destroy_graphics_pipeline(layout, pso);
}

#[test]
fn native_vulkan_executes_dynamic_rendering_draw_on_sparse_image() {
    let Some(ctx) = context() else {
        return;
    };
    if !ctx.caps.sparse_residency_image_2d {
        return;
    }
    let (img, reqs) = ctx.create_sparse_image_2d(64, 64, 1, RGBA8).expect("sparse 2D image");
    let mem = ctx.bind_sparse_image_2d(img, &reqs).expect("bind sparse 2D image");
    let view = ctx.create_image_view_2d(img, RGBA8).expect("image view");

    let vs_words: &[u32] = &[
        (0b0111111 << 25) | (1 << 17) | (0x06 << 9) | 256,
        (0b111110 << 26) | (1 << 11) | (12 << 4) | 0xf,
        (1 << 24) | (1 << 16) | (1 << 8) | 1,
        (0b1011_1111_1 << 23) | (0x01 << 16),
    ];
    let ps_words: &[u32] = &[
        (0b0111111 << 25) | (0 << 17) | (0x01 << 9) | 242,
        (0b111110 << 26) | (1 << 11) | (0 << 4) | 0xf,
        0,
        (0b1011_1111_1 << 23) | (0x01 << 16),
    ];
    let to_bytes = |ws: &[u32]| {
        let mut out = Vec::with_capacity(ws.len() * 4);
        for &w in ws {
            out.extend_from_slice(&w.to_le_bytes());
        }
        out
    };
    let vs_prog = victory_shader::ir::build(&to_bytes(vs_words), true, 8).expect("VS IR");
    let ps_prog = victory_shader::ir::build(&to_bytes(ps_words), true, 8).expect("PS IR");
    let vs_spv = victory_shader::emit::spirv::emit_vertex_bda(&vs_prog).expect("VS SPIR-V");
    let ps_spv = victory_shader::emit::spirv::emit_pixel_bda(&ps_prog).expect("PS SPIR-V");
    let (layout, pso) = ctx
        .compile_graphics_pipeline(&vs_spv.words, &ps_spv.words, &GraphicsPipelineDesc::new(RGBA8, 32))
        .expect("dynamic rendering graphics pipeline");

    let push = [0u32; 18];
    assert!(ctx.execute_graphics_pass(&GraphicsPass::new(layout, pso, view, (64, 64), &push, (3, 1))));

    ctx.destroy_graphics_pipeline(layout, pso);
    ctx.destroy_image_view(view);
    ctx.destroy_image(img);
    ctx.free_memory(mem);
}

#[test]
fn native_vulkan_sparse_zero_copy_host_import() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};
    let Some(ctx) = context() else {
        return;
    };
    let caps = crate::caps::Caps::unknown();
    let Some(sparse) = VkSparseBackend::new(&ctx, &caps) else {
        return;
    };
    // SAFETY: a fresh 64 KiB private allocation, released below.
    let host_ptr = unsafe { VirtualAlloc(std::ptr::null(), 65536, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
    assert!(!host_ptr.is_null());
    let addr = host_ptr as u64;
    if addr < ADDRESS_SPAN {
        let n = sparse.ensure_host_imported(addr, 65536);
        assert!(n <= 1);
        assert!(sparse.ensure_mapped(addr, 65536));
    }
    // SAFETY: `host_ptr` came from `VirtualAlloc` above and nothing uses it any more.
    unsafe { VirtualFree(host_ptr, 0, MEM_RELEASE) };
}

#[test]
fn native_vulkan_compiles_graphics_pipeline_with_descriptor_set_0() {
    let Some(ctx) = context() else {
        return;
    };
    let to_bytes = |ws: &[u32]| {
        let mut out = Vec::with_capacity(ws.len() * 4);
        for &w in ws {
            out.extend_from_slice(&w.to_le_bytes());
        }
        out
    };
    let vs_words: &[u32] = &[
        (0b0111111 << 25) | (1 << 17) | (0x06 << 9) | 256,
        (0b111110 << 26) | (1 << 11) | (12 << 4) | 0xf,
        (1 << 24) | (1 << 16) | (1 << 8) | 1,
        (0b1011_1111_1 << 23) | (0x01 << 16),
    ];
    // PS with MIMG image_sample so SPIR-V declares DescriptorSet 0 bindings 0/1/2.
    let ps_words: &[u32] = &[
        (0b111100 << 26) | (0x20 << 18) | (0xf << 8),
        0,
        (0b111110 << 26) | (1 << 11) | (0 << 4) | 0xf,
        0,
        (0b1011_1111_1 << 23) | (0x01 << 16),
    ];
    let vs_prog = victory_shader::ir::build(&to_bytes(vs_words), true, 8).expect("VS IR");
    let ps_prog = victory_shader::ir::build(&to_bytes(ps_words), true, 8).expect("PS IR");
    let vs_spv = victory_shader::emit::spirv::emit_vertex_bda(&vs_prog).expect("VS SPIR-V");
    let ps_spv = victory_shader::emit::spirv::emit_pixel_bda(&ps_prog).expect("PS SPIR-V");
    let (layout, pso) = ctx
        .compile_graphics_pipeline(&vs_spv.words, &ps_spv.words, &GraphicsPipelineDesc::new(RGBA8, 32))
        .expect("graphics pipeline with DescriptorSet 0");
    ctx.destroy_graphics_pipeline(layout, pso);
}

#[test]
fn native_vulkan_executes_graphics_pass_with_depth_and_descriptor_image() {
    let Some(ctx) = context() else {
        return;
    };
    if !ctx.caps.sparse_residency_image_2d {
        return;
    }
    let (color_view, cw, ch) = ctx
        .get_or_create_render_target(1, 64, 64, RGBA8)
        .expect("sparse color target");
    let (depth_view, dw, dh) = ctx
        .get_or_create_depth_target(2, 64, 64, vk::Format::D32_SFLOAT)
        .expect("sparse depth target");
    assert_eq!((cw, ch), (64, 64));
    assert_eq!((dw, dh), (64, 64));

    // Also exercise the descriptor write for binding 0 (sampled image).
    ctx.update_descriptor_set_image(
        0,
        vk::DescriptorType::SAMPLED_IMAGE,
        color_view,
        vk::Sampler::null(),
        vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
    );

    let vs_words: &[u32] = &[
        (0b0111111 << 25) | (1 << 17) | (0x06 << 9) | 256,
        (0b111110 << 26) | (1 << 11) | (12 << 4) | 0xf,
        (1 << 24) | (1 << 16) | (1 << 8) | 1,
        (0b1011_1111_1 << 23) | (0x01 << 16),
    ];
    let ps_words: &[u32] = &[
        (0b0111111 << 25) | (0 << 17) | (0x01 << 9) | 242,
        (0b111110 << 26) | (1 << 11) | (0 << 4) | 0xf,
        0,
        (0b1011_1111_1 << 23) | (0x01 << 16),
    ];
    let to_bytes = |ws: &[u32]| {
        let mut out = Vec::with_capacity(ws.len() * 4);
        for &w in ws {
            out.extend_from_slice(&w.to_le_bytes());
        }
        out
    };
    let vs_prog = victory_shader::ir::build(&to_bytes(vs_words), true, 8).expect("VS IR");
    let ps_prog = victory_shader::ir::build(&to_bytes(ps_words), true, 8).expect("PS IR");
    let vs_spv = victory_shader::emit::spirv::emit_vertex_bda(&vs_prog).expect("VS SPIR-V");
    let ps_spv = victory_shader::emit::spirv::emit_pixel_bda(&ps_prog).expect("PS SPIR-V");
    let (layout, pso) = ctx
        .compile_graphics_pipeline(
            &vs_spv.words,
            &ps_spv.words,
            &GraphicsPipelineDesc { depth_format: vk::Format::D32_SFLOAT, ..GraphicsPipelineDesc::new(RGBA8, 32) },
        )
        .expect("graphics pipeline with D32_SFLOAT depth");

    let push = [0u32; 32];
    let pass = GraphicsPass { depth_view: Some(depth_view), ..GraphicsPass::new(layout, pso, color_view, (64, 64), &push, (3, 1)) };
    assert!(ctx.execute_graphics_pass(&pass));
    assert!(ctx.has_render_target(1));
    let (rgba, rw, rh) = ctx.readback_render_target(1).expect("readback RGBA8 render target");
    assert_eq!((rw, rh), (64, 64));
    assert_eq!(rgba.len(), 64 * 64 * 4);
    // Clear value is (0, 0, 0, 1.0) -> alpha channel must be 255.
    assert_eq!(rgba[3], 255);
    ctx.destroy_graphics_pipeline(layout, pso);
}
