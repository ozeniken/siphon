//! The interface's glyphs and pictures, kept in memory while the window has no
//! graphics device.
//!
//! ZGUI rasterises a glyph or a picture once and trusts its atlas to keep it, so
//! a new device has to be given the old one's atlas. ZGUI creates those textures
//! without `COPY_SRC`, so they are read by drawing them into ones that have it.

use std::collections::BTreeMap;

use eros::Context as _;
use zgui::atlas::SinkError;
use zgui::atlas::TextureFormat;
use zgui::atlas::TextureId;
use zgui::atlas::TextureSink;
use zgui::geom::Device;
use zgui::geom::Point;
use zgui::geom::Rect;
use zgui::geom::Size;
use zgui::surface::wgpu;
use zgui_render_wgpu::Gpu;

/// What an atlas texture was created as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shape {
    pub size: Size<i32, Device>,
    pub format: TextureFormat,
    pub mips: u32,
}

impl Shape {
    fn level(self, mip: u32) -> Size<i32, Device> {
        let half = |side: i32| (side.max(1) >> mip).max(1);
        Size::new(half(self.size.width), half(self.size.height))
    }
}

/// Every atlas texture's texels, by level. Uploads land here while there is no
/// device to take them.
#[derive(Default)]
pub struct AtlasCopy {
    textures: BTreeMap<TextureId, (Shape, Vec<Vec<u8>>)>,
}

impl AtlasCopy {
    /// Reads `shapes` back from `gpu`. `bind_group` is what ZGUI reads a texture
    /// through.
    pub fn read<'a>(
        gpu: &Gpu,
        shapes: &BTreeMap<TextureId, Shape>,
        bind_group: impl Fn(TextureId) -> Option<&'a wgpu::BindGroup>,
    ) -> eros::Result<Self> {
        let reader = Reader::new(gpu);
        let mut textures = BTreeMap::new();
        for (id, shape) in shapes {
            let bind_group = bind_group(*id).context("an atlas texture is missing")?;
            let levels = (0..shape.mips)
                .map(|mip| reader.level(gpu, bind_group, *shape, mip))
                .collect::<eros::Result<Vec<_>>>()?;
            textures.insert(*id, (*shape, levels));
        }
        Ok(Self { textures })
    }

    /// Creates and fills every texture in `sink`.
    pub fn write(&self, sink: &mut dyn TextureSink) -> Result<(), SinkError> {
        for (id, (shape, levels)) in &self.textures {
            sink.create_texture_with_mips(*id, shape.size, shape.format, shape.mips)?;
            for (mip, bytes) in (0..).zip(levels) {
                let bounds = Rect::new(Point::new(0, 0), shape.level(mip));
                sink.write_texture_mip(*id, mip, bounds, shape.format, bytes)?;
            }
        }
        Ok(())
    }

    pub fn bytes(&self) -> usize {
        self.textures
            .values()
            .flat_map(|(_, levels)| levels)
            .map(Vec::len)
            .sum()
    }
}

impl TextureSink for AtlasCopy {
    fn create_texture(
        &mut self,
        texture: TextureId,
        size: Size<i32, Device>,
        format: TextureFormat,
    ) -> Result<(), SinkError> {
        self.create_texture_with_mips(texture, size, format, 1)
    }

    fn create_texture_with_mips(
        &mut self,
        texture: TextureId,
        size: Size<i32, Device>,
        format: TextureFormat,
        mip_levels: u32,
    ) -> Result<(), SinkError> {
        let shape = Shape {
            size,
            format,
            mips: mip_levels.max(1),
        };
        let levels = (0..shape.mips)
            .map(|mip| {
                let size = shape.level(mip);
                vec![0; row_bytes(size.width, format) * side(size.height)]
            })
            .collect();
        self.textures.insert(texture, (shape, levels));
        Ok(())
    }

    fn write_texture(
        &mut self,
        texture: TextureId,
        bounds: Rect<i32, Device>,
        format: TextureFormat,
        bytes: &[u8],
    ) -> Result<(), SinkError> {
        self.write_texture_mip(texture, 0, bounds, format, bytes)
    }

    fn write_texture_mip(
        &mut self,
        texture: TextureId,
        mip: u32,
        bounds: Rect<i32, Device>,
        format: TextureFormat,
        bytes: &[u8],
    ) -> Result<(), SinkError> {
        let refused = || SinkError::new(format!("{bounds:?} does not fit {texture:?}"));
        let (shape, levels) = self.textures.get_mut(&texture).ok_or_else(refused)?;
        let stride = row_bytes(shape.level(mip).width, format);
        let level = levels.get_mut(mip as usize).ok_or_else(refused)?;
        let row = row_bytes(bounds.size.width, format);
        if row == 0 {
            return Ok(());
        }
        let left = row_bytes(bounds.origin.x, format);
        if left + row > stride {
            return Err(refused());
        }
        for (y, from) in (side(bounds.origin.y)..).zip(bytes.chunks_exact(row)) {
            let start = y * stride + left;
            level
                .get_mut(start..start + row)
                .ok_or_else(refused)?
                .copy_from_slice(from);
        }
        Ok(())
    }

    fn destroy_texture(&mut self, texture: TextureId) {
        self.textures.remove(&texture);
    }
}

fn side(length: i32) -> usize {
    usize::try_from(length).unwrap_or(0)
}

fn row_bytes(width: i32, format: TextureFormat) -> usize {
    side(width) * format.bytes_per_texel() as usize
}

const fn device_format(format: TextureFormat) -> wgpu::TextureFormat {
    match format {
        TextureFormat::R8Unorm => wgpu::TextureFormat::R8Unorm,
        TextureFormat::Rgba8Unorm => wgpu::TextureFormat::Rgba8Unorm,
    }
}

/// One triangle over the target. The instance names the level to read.
const SHADER: &str = "
@group(0) @binding(0) var source: texture_2d<f32>;

struct Corner {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat) level: u32,
}

@vertex
fn vertex(@builtin(vertex_index) index: u32, @builtin(instance_index) level: u32) -> Corner {
    let at = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return Corner(vec4<f32>(at * 2.0 - 1.0, 0.0, 1.0), level);
}

@fragment
fn fragment(corner: Corner) -> @location(0) vec4<f32> {
    return textureLoad(source, vec2<i32>(corner.position.xy), corner.level);
}
";

struct Reader {
    coverage: wgpu::RenderPipeline,
    color: wgpu::RenderPipeline,
}

impl Reader {
    fn new(gpu: &Gpu) -> Self {
        let device = gpu.device();
        // The same entries as ZGUI's own layout for an atlas texture: wgpu takes
        // equal layouts for one.
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("siphon.atlas"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("siphon.atlas"),
            bind_group_layouts: &[Some(&layout)],
            ..Default::default()
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("siphon.atlas"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let pipeline = |format| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("siphon.atlas"),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vertex"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fragment"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &[Some(device_format(format).into())],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        Self {
            coverage: pipeline(TextureFormat::R8Unorm),
            color: pipeline(TextureFormat::Rgba8Unorm),
        }
    }

    /// One level's texels, in tightly packed rows.
    fn level(
        &self,
        gpu: &Gpu,
        bind_group: &wgpu::BindGroup,
        shape: Shape,
        mip: u32,
    ) -> eros::Result<Vec<u8>> {
        let device = gpu.device();
        let size = shape.level(mip);
        let extent = wgpu::Extent3d {
            width: size.width.cast_unsigned(),
            height: size.height.cast_unsigned(),
            depth_or_array_layers: 1,
        };
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("siphon.atlas"),
            size: extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: device_format(shape.format),
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let row = extent.width * shape.format.bytes_per_texel();
        let padded = row.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("siphon.atlas"),
            size: u64::from(padded) * u64::from(extent.height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("siphon.atlas"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations::default(),
                })],
                ..Default::default()
            });
            pass.set_pipeline(match shape.format {
                TextureFormat::R8Unorm => &self.coverage,
                TextureFormat::Rgba8Unorm => &self.color,
            });
            pass.set_bind_group(0, bind_group, &[]);
            pass.draw(0..3, mip..mip + 1);
        }
        encoder.copy_texture_to_buffer(
            target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
                    rows_per_image: None,
                },
            },
            extent,
        );
        gpu.queue().submit([encoder.finish()]);

        let (sender, mapped) = std::sync::mpsc::channel();
        buffer.map_async(wgpu::MapMode::Read, .., move |result| {
            let _ = sender.send(result);
        });
        device
            .poll(wgpu::PollType::wait_indefinitely())
            .context("wait for the atlas")?;
        mapped
            .recv()
            .context("the atlas was not read")?
            .context("map the atlas")?;
        let texels = buffer
            .get_mapped_range(..)
            .context("read the atlas")?
            .chunks_exact(padded as usize)
            .flat_map(|padded| &padded[..row as usize])
            .copied()
            .collect();
        Ok(texels)
    }
}

#[cfg(test)]
mod tests {
    use zgui::atlas::TextureKind;
    use zgui::geom::Scale;
    use zgui::render::RenderTarget;
    use zgui_render_wgpu::SharedGraphics;

    use super::*;

    /// The same uploads, to the graphics device and to memory.
    fn upload(sink: &mut dyn TextureSink, id: TextureId, shape: Shape) {
        sink.create_texture_with_mips(id, shape.size, shape.format, shape.mips)
            .expect("create");
        for mip in 0..shape.mips {
            let whole = shape.level(mip);
            // Not the whole level, so that rows start and end inside it.
            let size = Size::new((whole.width - 1).max(1), (whole.height - 1).max(1));
            let origin = Point::new(whole.width - size.width, whole.height - size.height);
            let length = row_bytes(size.width, shape.format) * side(size.height);
            let bytes: Vec<u8> = (0..length)
                .map(|at| (at * 31 + mip as usize * 7) as u8)
                .collect();
            let bounds = Rect::new(origin, size);
            sink.write_texture_mip(id, mip, bounds, shape.format, &bytes)
                .expect("write");
        }
    }

    #[test]
    fn an_atlas_comes_back_as_it_was() {
        let Ok((gpu, _)) = crate::gpu::create() else {
            eprintln!("skipped: no Vulkan device");
            return;
        };
        let renderer = || {
            SharedGraphics::with_gpu(std::sync::Arc::clone(&gpu))
                .renderer_offscreen(
                    RenderTarget {
                        size: Size::new(64, 64),
                        scale: Scale::new(1.0),
                        opaque: true,
                    },
                    wgpu::TextureFormat::Bgra8Unorm,
                    true,
                )
                .expect("a renderer")
        };
        let glyphs = Shape {
            size: Size::new(301, 40),
            format: TextureFormat::R8Unorm,
            mips: 1,
        };
        let picture = Shape {
            size: Size::new(50, 20),
            format: TextureFormat::Rgba8Unorm,
            mips: 3,
        };
        let id = |kind| TextureId { kind, index: 0 };
        let shapes = BTreeMap::from([
            (id(TextureKind::Mono), glyphs),
            (id(TextureKind::Image), picture),
        ]);

        let mut first = renderer();
        let mut kept = AtlasCopy::default();
        for (id, shape) in &shapes {
            upload(first.atlas(), *id, *shape);
            upload(&mut kept, *id, *shape);
        }
        let read = |renderer: &mut zgui_render_wgpu::WgpuRenderer| {
            let atlas = renderer.atlas();
            AtlasCopy::read(&gpu, &shapes, |texture| atlas.bind_group(texture)).expect("read")
        };
        let copy = read(&mut first);
        assert!(copy.textures == kept.textures, "read back wrong");

        let mut second = renderer();
        copy.write(second.atlas()).expect("write");
        assert!(
            read(&mut second).textures == kept.textures,
            "restored wrong"
        );
    }
}
