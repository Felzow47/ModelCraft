//! The lines and fills of a sheet or view, kept on the GPU: millions of them, too many for egui
//! to lay out again at every frame. Drawn as egui draws lines and meshes.

use eframe::wgpu;
use sw_format::{Fill2d, Sheet2d};
use wgpu::util::DeviceExt;

/// A line's segment (its ends; its paper width and 0) or a filled triangle.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct Piece {
    pts: [[f32; 2]; 3],
    color: [u8; 3],
    kind: u8,
}

/// `Piece::kind`: a segment, joined to another one at its start, at its end; a triangle.
const JOINED: [u8; 2] = [1, 2];
const TRIANGLE: u8 = 4;

/// Most bytes in one GPU buffer (many adapters refuse more than 256 MiB).
const CHUNK_BYTES: usize = 128 << 20;

/// What a sheet draws, from under to over: its fills, its thin model edges, its strokes, a mask
/// over the strokes before its own.
fn pieces(sh: &Sheet2d) -> Vec<Piece> {
    let mut out = Vec::with_capacity(sh.fine.len() + sh.strokes.len() + sh.fills.iter().map(|f| f.tris.len()).sum::<usize>());
    let fill = |out: &mut Vec<Piece>, f: &Fill2d| out.extend(f.tris.iter().map(|&pts| Piece { pts, color: f.color, kind: TRIANGLE }));
    for f in sh.fills.iter().filter(|f| f.under.is_none()) {
        fill(&mut out, f);
    }
    // (a pixel wide at any zoom)
    out.extend(sh.fine.iter().map(|&[a, b]| Piece { pts: [a, b, [0.0; 2]], color: [90; 3], kind: 0 }));
    let mut masks: Vec<&Fill2d> = sh.fills.iter().filter(|f| f.under.is_some()).collect();
    masks.sort_by_key(|f| f.under);
    let mut masks = masks.into_iter().peekable();
    for (i, st) in sh.strokes.iter().enumerate() {
        while let Some(f) = masks.next_if(|f| f.under.is_some_and(|u| u <= i)) {
            fill(&mut out, f);
        }
        let last = st.pts.len().saturating_sub(2);
        for (k, w) in st.pts.windows(2).enumerate() {
            let kind = if k > 0 { JOINED[0] } else { 0 } | if k < last { JOINED[1] } else { 0 };
            out.push(Piece { pts: [w[0], w[1], [st.width, 0.0]], color: st.color, kind });
        }
    }
    for f in masks {
        fill(&mut out, f);
    }
    out
}

/// A sheet's lines and fills on the GPU.
pub struct SheetGpu {
    pipeline: wgpu::RenderPipeline,
    bind: wgpu::BindGroup,
    view: wgpu::Buffer,
    /// (buffer, pieces in it)
    chunks: Vec<(wgpu::Buffer, u32)>,
}

impl SheetGpu {
    /// None when the GPU refuses it (its memory full, a buffer beyond its limits).
    pub fn new(device: &wgpu::Device, format: wgpu::TextureFormat, sh: &Sheet2d) -> Option<SheetGpu> {
        let errors = crate::crash::gpu_errors().0;
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("sheet"), source: wgpu::ShaderSource::Wgsl(include_str!("sheet.wgsl").into()) });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("sheet"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<Piece>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2, 2 => Float32x2, 3 => Uint8x4],
                })],
            },
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some(if format.is_srgb() { "fs_srgb" } else { "fs" }),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState { format, blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING), write_mask: wgpu::ColorWrites::ALL })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let view = device.create_buffer(&wgpu::BufferDescriptor { label: Some("sheet view"), size: 32, usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("sheet view"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[wgpu::BindGroupEntry { binding: 0, resource: view.as_entire_binding() }],
        });
        let chunk = |c: &[Piece]| (device.create_buffer_init(&wgpu::util::BufferInitDescriptor { label: Some("sheet"), contents: bytemuck::cast_slice(c), usage: wgpu::BufferUsages::VERTEX }), c.len() as u32);
        let most = CHUNK_BYTES.min(device.limits().max_buffer_size as usize) / std::mem::size_of::<Piece>();
        let gpu = SheetGpu { pipeline, bind, view, chunks: pieces(sh).chunks(most).map(chunk).collect() };
        (crate::crash::gpu_errors().0 == errors).then_some(gpu)
    }
}

/// One frame of a sheet: its paper point `mid` at `center` (points from the left top corner of
/// the painted rectangle, of size `size`), `scale` points a paper metre.
pub struct SheetPaint {
    pub gpu: std::sync::Arc<SheetGpu>,
    pub mid: [f32; 2],
    pub center: [f32; 2],
    pub size: [f32; 2],
    pub scale: f32,
}

impl egui_wgpu::CallbackTrait for SheetPaint {
    fn prepare(&self, _: &wgpu::Device, queue: &wgpu::Queue, screen: &egui_wgpu::ScreenDescriptor, _: &mut wgpu::CommandEncoder, _: &mut egui_wgpu::CallbackResources) -> Vec<wgpu::CommandBuffer> {
        let v = [self.mid[0], self.mid[1], self.center[0], self.center[1], self.size[0], self.size[1], self.scale, screen.pixels_per_point];
        queue.write_buffer(&self.gpu.view, 0, bytemuck::cast_slice(&v));
        Vec::new()
    }

    fn paint(&self, _: egui::PaintCallbackInfo, pass: &mut wgpu::RenderPass<'static>, _: &egui_wgpu::CallbackResources) {
        pass.set_pipeline(&self.gpu.pipeline);
        pass.set_bind_group(0, &self.gpu.bind, &[]);
        for (b, n) in &self.gpu.chunks {
            pass.set_vertex_buffer(0, b.slice(..));
            pass.draw(0..6, 0..*n);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sw_format::Stroke2d;

    #[test]
    fn masks_between_strokes() {
        let st = |n: usize| Stroke2d { pts: (0..n).map(|x| [x as f32, 0.0]).collect(), width: 0.1, color: [n as u8; 3] };
        let fill = |c: u8, under| Fill2d { tris: vec![[[0.0; 2]; 3]], color: [c; 3], under };
        let sh = Sheet2d { strokes: vec![st(2), st(4), st(1), st(2)], fills: vec![fill(10, Some(9)), fill(11, Some(1)), fill(12, None)], fine: vec![[[0.0; 2]; 2]], ..Default::default() };
        // (colour, kind): the plain fill, the thin edge, the first stroke, the mask under the
        // second, its three joined segments, the last stroke, the mask over all
        let got: Vec<(u8, u8)> = pieces(&sh).iter().map(|p| (p.color[0], p.kind)).collect();
        assert_eq!(got, [(12, 4), (90, 0), (2, 0), (11, 4), (4, 2), (4, 3), (4, 1), (2, 0), (10, 4)]);
    }
}
