//! GPU treemap: one instanced draw of every visible file, cushion-shaded in the fragment shader.
//! All styling (seams, grooves, shading) is painted inside blocks and never changes their area.
use eframe::egui;
use eframe::egui_wgpu::{self, wgpu};
use std::sync::Arc;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Instance { pub rect: [f32; 4], pub surf: [f32; 4], pub prect: [f32; 4], pub color: u32 }

const SHADER: &str = r#"
struct U { o: vec2<f32>, s: vec2<f32>, hover: vec4<f32> };
@group(0) @binding(0) var<uniform> u: U;
struct Out {
    @builtin(position) pos: vec4<f32>, @location(0) p: vec2<f32>, @location(1) surf: vec4<f32>,
    @location(2) color: vec3<f32>, @location(3) rect: vec4<f32>, @location(4) prect: vec4<f32>,
};
@vertex fn vs(@builtin(vertex_index) vi: u32, @location(0) rect: vec4<f32>, @location(1) surf: vec4<f32>,
              @location(2) prect: vec4<f32>, @location(3) color: u32) -> Out {
    var corners = array<vec2<f32>, 6>(vec2(0.,0.), vec2(1.,0.), vec2(0.,1.), vec2(0.,1.), vec2(1.,0.), vec2(1.,1.));
    let p = rect.xy + corners[vi] * rect.zw;
    let n = (p - u.o) * u.s;
    var o: Out;
    o.pos = vec4(n.x * 2.0 - 1.0, 1.0 - n.y * 2.0, 0.0, 1.0);
    o.p = p; o.surf = surf; o.rect = rect; o.prect = prect;
    let c = unpack4x8unorm(color); // 0xRRGGBB little-endian -> (B,G,R,0)
    o.color = vec3(c.z, c.y, c.x);
    return o;
}
fn edge_px(p: vec2<f32>, r: vec4<f32>, upp: vec2<f32>) -> f32 {
    let d = min(p - r.xy, r.xy + r.zw - p) / upp;
    return min(d.x, d.y);
}
@fragment fn fs(i: Out) -> @location(0) vec4<f32> {
    let upp = max(fwidth(i.p), vec2(1e-9));                  // world units per pixel
    let size_px = min(i.rect.z / upp.x, i.rect.w / upp.y);
    let lod = smoothstep(1.5, 7.0, size_px);                  // tiny blocks render flat: no sub-pixel noise
    let n = normalize(vec3(-(2.0 * i.surf.x * i.p.x + i.surf.y), -(2.0 * i.surf.z * i.p.y + i.surf.w), 1.0));
    let l = normalize(vec3(-1.0, -1.4, 6.0));
    let diffuse = max(dot(n, l), 0.0);
    let spec = pow(max(dot(n, normalize(l + vec3(0.0, 0.0, 1.0))), 0.0), 70.0) * 0.35 * lod;
    var col = i.color * mix(0.72, 0.12 + 0.92 * diffuse, lod) + vec3(spec);
    col *= mix(1.0, mix(0.68, 1.0, smoothstep(0.0, 1.0, edge_px(i.p, i.rect, upp))), lod);
    let e = edge_px(i.p, i.prect, upp);
    col *= (1.0 - 0.25 * exp(-e / 7.0)) * mix(0.35, 1.0, smoothstep(0.0, 1.5, e));
    let h = u.hover;
    if (h.z > 0.0 && (any(i.p < h.xy) || any(i.p > h.xy + h.zw))) { col *= 0.72; }
    return vec4(col, 1.0);
}
"#;

pub struct Gpu { pipeline: wgpu::RenderPipeline, instances: wgpu::Buffer, n: u32, seq: u64, uniform: wgpu::Buffer, bind: wgpu::BindGroup }

pub fn init(rs: &egui_wgpu::RenderState) {
    let d = &rs.device;
    let module = d.create_shader_module(wgpu::ShaderModuleDescriptor { label: None, source: wgpu::ShaderSource::Wgsl(SHADER.into()) });
    let uniform = d.create_buffer(&wgpu::BufferDescriptor { label: None, size: 32, usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });
    let bgl = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor { label: None, entries: &[wgpu::BindGroupLayoutEntry {
        binding: 0, visibility: wgpu::ShaderStages::VERTEX_FRAGMENT, ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None }, count: None }] });
    let bind = d.create_bind_group(&wgpu::BindGroupDescriptor { label: None, layout: &bgl, entries: &[wgpu::BindGroupEntry { binding: 0, resource: uniform.as_entire_binding() }] });
    let layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: None, bind_group_layouts: &[Some(&bgl)], immediate_size: 0 });
    let pipeline = d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("treemap"),
        layout: Some(&layout),
        vertex: wgpu::VertexState { module: &module, entry_point: Some("vs"), compilation_options: Default::default(),
            buffers: &[Some(wgpu::VertexBufferLayout { array_stride: std::mem::size_of::<Instance>() as u64, step_mode: wgpu::VertexStepMode::Instance,
                attributes: &wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32x4, 2 => Float32x4, 3 => Uint32] })] },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState { module: &module, entry_point: Some("fs"), compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState { format: rs.target_format, blend: None, write_mask: wgpu::ColorWrites::ALL })] }),
        multiview_mask: None,
        cache: None,
    });
    let instances = d.create_buffer(&wgpu::BufferDescriptor { label: None, size: 64, usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });
    rs.renderer.write().callback_resources.insert(Gpu { pipeline, instances, n: 0, seq: 0, uniform, bind });
}

/// One frame's treemap draw. `layout`: the newest layout's number and blocks. With every frame, because a frame
/// may be dropped before it's drawn; the GPU gets them once.
pub struct Draw { pub view: [f32; 4], pub hover: [f32; 4], pub layout: Option<(u64, Arc<Vec<Instance>>)> }

impl egui_wgpu::CallbackTrait for Draw {
    fn prepare(&self, d: &wgpu::Device, q: &wgpu::Queue, _: &egui_wgpu::ScreenDescriptor, _: &mut wgpu::CommandEncoder, res: &mut egui_wgpu::CallbackResources) -> Vec<wgpu::CommandBuffer> {
        let g: &mut Gpu = res.get_mut().unwrap();
        let (v, h) = (self.view, self.hover);
        q.write_buffer(&g.uniform, 0, bytemuck::cast_slice(&[v[0], v[1], 1.0 / v[2], 1.0 / v[3], h[0], h[1], h[2], h[3]]));
        if let Some((seq, inst)) = self.layout.as_ref().filter(|l| l.0 != g.seq) {
            g.seq = *seq;
            // Never ask the GPU for more than it allows (that panics); level-of-detail keeps us far below it.
            let max = d.limits().max_buffer_size as usize / std::mem::size_of::<Instance>();
            let inst = &inst[..inst.len().min(max)];
            let bytes: &[u8] = bytemuck::cast_slice(inst);
            if bytes.len() as u64 > g.instances.size() {
                g.instances = d.create_buffer(&wgpu::BufferDescriptor { label: None, size: bytes.len() as u64,
                    usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });
            }
            if !bytes.is_empty() { q.write_buffer(&g.instances, 0, bytes); }
            g.n = inst.len() as u32;
        }
        Vec::new()
    }
    fn paint(&self, _: egui::PaintCallbackInfo, rp: &mut wgpu::RenderPass<'static>, res: &egui_wgpu::CallbackResources) {
        let g: &Gpu = res.get().unwrap();
        if g.n == 0 { return; }
        rp.set_pipeline(&g.pipeline);
        rp.set_bind_group(0, &g.bind, &[]);
        rp.set_vertex_buffer(0, g.instances.slice(..));
        rp.draw(0..6, 0..g.n);
    }
}
