//! Graphics pipeline state in Vulkan terms, and its translation from D3D12.
//!
//! A [`GraphicsPipelineDesc`] is everything a native graphics pipeline is
//! built from besides its SPIR-V, and with the shader hashes it is the
//! pipeline cache key. [`PsoState`] is the part a title's D3D12 pipeline
//! state decides.

use ash::vk;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_CULL_MODE_FRONT, D3D12_CULL_MODE_NONE, D3D12_DEPTH_STENCIL_DESC, D3D12_RASTERIZER_DESC,
    D3D12_RENDER_TARGET_BLEND_DESC,
};

/// Color blend of render target 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Blend {
    pub enable: bool,
    pub src_color: vk::BlendFactor,
    pub dst_color: vk::BlendFactor,
    pub color_op: vk::BlendOp,
    pub src_alpha: vk::BlendFactor,
    pub dst_alpha: vk::BlendFactor,
    pub alpha_op: vk::BlendOp,
    pub write_mask: vk::ColorComponentFlags,
}

impl Blend {
    /// Straight alpha over the target: the state used where the title gave none.
    pub const ALPHA: Self = Self {
        enable: true,
        src_color: vk::BlendFactor::SRC_ALPHA,
        dst_color: vk::BlendFactor::ONE_MINUS_SRC_ALPHA,
        color_op: vk::BlendOp::ADD,
        src_alpha: vk::BlendFactor::ONE,
        dst_alpha: vk::BlendFactor::ONE_MINUS_SRC_ALPHA,
        alpha_op: vk::BlendOp::ADD,
        write_mask: vk::ColorComponentFlags::RGBA,
    };

    /// [`Blend::ALPHA`] switched off: the source replaces the target.
    pub const OPAQUE: Self = Self { enable: false, ..Self::ALPHA };
}

/// The part of a graphics pipeline the title's D3D12 state decides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PsoState {
    pub blend: Blend,
    pub cull: vk::CullModeFlags,
    /// Only with a depth attachment: without one, depth is off whatever these say.
    pub depth_test: bool,
    pub depth_write: bool,
    pub depth_compare: vk::CompareOp,
}

impl Default for PsoState {
    /// Alpha blend, no culling, depth test and write at `LESS_OR_EQUAL`.
    fn default() -> Self {
        Self {
            blend: Blend::ALPHA,
            cull: vk::CullModeFlags::NONE,
            depth_test: true,
            depth_write: true,
            depth_compare: vk::CompareOp::LESS_OR_EQUAL,
        }
    }
}

impl PsoState {
    /// The Vulkan state of a D3D12 pipeline's render target 0, rasterizer
    /// and depth-stencil descriptions.
    pub fn from_d3d12(
        rt0: &D3D12_RENDER_TARGET_BLEND_DESC,
        raster: &D3D12_RASTERIZER_DESC,
        depth: &D3D12_DEPTH_STENCIL_DESC,
    ) -> Self {
        Self {
            blend: Blend {
                enable: rt0.BlendEnable.as_bool(),
                src_color: blend_factor(rt0.SrcBlend.0),
                dst_color: blend_factor(rt0.DestBlend.0),
                color_op: blend_op(rt0.BlendOp.0),
                src_alpha: blend_factor(rt0.SrcBlendAlpha.0),
                dst_alpha: blend_factor(rt0.DestBlendAlpha.0),
                alpha_op: blend_op(rt0.BlendOpAlpha.0),
                // D3D12_COLOR_WRITE_ENABLE_{RED,GREEN,BLUE,ALPHA} are the
                // Vulkan R, G, B, A bits.
                write_mask: vk::ColorComponentFlags::from_raw(u32::from(rt0.RenderTargetWriteMask) & 0xf),
            },
            cull: match raster.CullMode {
                D3D12_CULL_MODE_NONE => vk::CullModeFlags::NONE,
                D3D12_CULL_MODE_FRONT => vk::CullModeFlags::FRONT,
                _ => vk::CullModeFlags::BACK,
            },
            depth_test: depth.DepthEnable.as_bool(),
            depth_write: depth.DepthWriteMask.0 != 0,
            depth_compare: compare_op(depth.DepthFunc.0),
        }
    }
}

/// D3D12 `D3D12_BLEND` (1-based) to `VkBlendFactor`; unknown is `ONE`.
fn blend_factor(b: i32) -> vk::BlendFactor {
    use vk::BlendFactor as F;
    match b {
        1 => F::ZERO,
        2 => F::ONE,
        3 => F::SRC_COLOR,
        4 => F::ONE_MINUS_SRC_COLOR,
        5 => F::SRC_ALPHA,
        6 => F::ONE_MINUS_SRC_ALPHA,
        7 => F::DST_ALPHA,
        8 => F::ONE_MINUS_DST_ALPHA,
        9 => F::DST_COLOR,
        10 => F::ONE_MINUS_DST_COLOR,
        11 => F::SRC_ALPHA_SATURATE,
        14 => F::CONSTANT_COLOR,
        15 => F::ONE_MINUS_CONSTANT_COLOR,
        _ => F::ONE,
    }
}

/// D3D12 `D3D12_COMPARISON_FUNC` (1-based, NEVER..ALWAYS in Vulkan's order)
/// to `VkCompareOp`; unknown is `LESS_OR_EQUAL`.
fn compare_op(f: i32) -> vk::CompareOp {
    match f {
        1..=8 => vk::CompareOp::from_raw(f - 1),
        _ => vk::CompareOp::LESS_OR_EQUAL,
    }
}

/// D3D12 `D3D12_BLEND_OP` (1-based) to `VkBlendOp`; unknown is `ADD`.
fn blend_op(op: i32) -> vk::BlendOp {
    match op {
        2 => vk::BlendOp::SUBTRACT,
        3 => vk::BlendOp::REVERSE_SUBTRACT,
        4 => vk::BlendOp::MIN,
        5 => vk::BlendOp::MAX,
        _ => vk::BlendOp::ADD,
    }
}

/// One vertex buffer binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VertexBinding {
    pub binding: u32,
    pub stride: u32,
    pub per_instance: bool,
}

/// One vertex attribute.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VertexAttr {
    pub location: u32,
    pub binding: u32,
    pub format: vk::Format,
    pub offset: u32,
}

/// What a native graphics pipeline is built from besides its two SPIR-V
/// modules.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GraphicsPipelineDesc {
    pub color_format: vk::Format,
    /// `UNDEFINED` for no depth attachment.
    pub depth_format: vk::Format,
    pub topology: vk::PrimitiveTopology,
    pub state: PsoState,
    pub bindings: Vec<VertexBinding>,
    pub attrs: Vec<VertexAttr>,
    /// Push-constant dwords visible to both stages.
    pub push_dwords: u32,
}

impl GraphicsPipelineDesc {
    /// A triangle list into `color_format`, no depth, no vertex input,
    /// default state.
    pub fn new(color_format: vk::Format, push_dwords: u32) -> Self {
        Self {
            color_format,
            depth_format: vk::Format::UNDEFINED,
            topology: vk::PrimitiveTopology::TRIANGLE_LIST,
            state: PsoState::default(),
            bindings: Vec::new(),
            attrs: Vec::new(),
            push_dwords,
        }
    }

    pub fn has_depth(&self) -> bool {
        self.depth_format != vk::Format::UNDEFINED
    }
}

/// Index-buffer binding parameters for [`GraphicsPass::indexed`].
#[derive(Copy, Clone, Debug)]
pub struct VkIndexedDraw {
    pub buffer: vk::Buffer,
    pub offset: u64,
    pub index_type: vk::IndexType,
    pub first_index: u32,
    pub vertex_offset: i32,
    pub first_instance: u32,
}

/// One draw into a color target (and optional depth target), batched by
/// [`super::VkContext::execute_graphics_pass`].
#[derive(Clone, Copy, Debug)]
pub struct GraphicsPass<'a> {
    pub layout: vk::PipelineLayout,
    pub pipeline: vk::Pipeline,
    pub color_view: vk::ImageView,
    pub depth_view: Option<vk::ImageView>,
    pub width: u32,
    pub height: u32,
    pub push_constants: &'a [u32],
    pub vertex_count: u32,
    pub instance_count: u32,
    pub indexed: Option<VkIndexedDraw>,
    /// `(binding, buffer, offset)`.
    pub vertex_buffers: &'a [(u32, vk::Buffer, u64)],
    /// Render targets the draw samples: moved to shader-read layout around it.
    pub sampled_rt_images: &'a [vk::Image],
}

impl<'a> GraphicsPass<'a> {
    /// A non-indexed draw with no vertex buffers, no depth and no sampled
    /// targets.
    pub fn new(
        layout: vk::PipelineLayout,
        pipeline: vk::Pipeline,
        color_view: vk::ImageView,
        (width, height): (u32, u32),
        push_constants: &'a [u32],
        (vertex_count, instance_count): (u32, u32),
    ) -> Self {
        Self {
            layout,
            pipeline,
            color_view,
            depth_view: None,
            width,
            height,
            push_constants,
            vertex_count,
            instance_count,
            indexed: None,
            vertex_buffers: &[],
            sampled_rt_images: &[],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn d3d12_comparison_funcs_map_in_order() {
        assert_eq!(compare_op(1), vk::CompareOp::NEVER);
        assert_eq!(compare_op(4), vk::CompareOp::LESS_OR_EQUAL);
        assert_eq!(compare_op(8), vk::CompareOp::ALWAYS);
        assert_eq!(compare_op(0), vk::CompareOp::LESS_OR_EQUAL);
    }

    #[test]
    fn d3d12_blend_factors_keep_the_old_table() {
        // The raw values the hand-written table produced.
        let old = [(1, 0), (2, 1), (3, 2), (4, 3), (5, 6), (6, 7), (7, 8), (8, 9), (9, 4), (10, 5), (11, 14), (14, 10), (15, 11), (99, 1)];
        for (d3d, vk_raw) in old {
            assert_eq!(blend_factor(d3d).as_raw(), vk_raw, "D3D12_BLEND {d3d}");
        }
        let old_ops = [(1, 0), (2, 1), (3, 2), (4, 3), (5, 4), (0, 0)];
        for (d3d, vk_raw) in old_ops {
            assert_eq!(blend_op(d3d).as_raw(), vk_raw, "D3D12_BLEND_OP {d3d}");
        }
    }

    #[test]
    fn default_state_is_the_old_default() {
        let s = PsoState::default();
        assert_eq!(
            (s.blend.src_color.as_raw(), s.blend.dst_color.as_raw(), s.blend.src_alpha.as_raw(), s.blend.dst_alpha.as_raw()),
            (6, 7, 1, 7)
        );
        assert_eq!(s.depth_compare.as_raw(), 3);
        assert_eq!(s.blend.write_mask.as_raw(), 0xf);
    }
}
