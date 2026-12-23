use super::*;
use gpui::{CustomPass, PaintCustom};
use std::cell::Cell;
use std::hash::{Hash, Hasher};
use std::rc::Weak;

type Source = &'static str;

#[derive(PartialEq, Eq)]
struct Key(Source, Source, wgpu::TextureFormat, Source);

impl Hash for Key {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Compare the full WGSL on equality, but don't hash it on every draw.
        (self.0, self.1, self.2, self.3.len()).hash(state);
    }
}

struct CachedPipeline {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    #[cfg(not(target_family = "wasm"))]
    inline_shape: Option<(usize, usize)>,
}

// Both bindings are uniforms. Keep the chunk mapped until its first draw,
// then seal it for every scene that still references it.
struct Chunk {
    buffer: wgpu::Buffer,
    next: Cell<Option<u64>>,
}

impl Chunk {
    fn write(&self, offset: u64, bytes: &[u8]) -> Result<wgpu::BindingResource<'_>> {
        let size = bytes.len() as u64;
        self.buffer
            .get_mapped_range_mut(offset..offset + size)?
            .copy_from_slice(bytes);
        Ok(wgpu::BindingResource::Buffer(wgpu::BufferBinding {
            buffer: &self.buffer,
            offset,
            size: NonZeroU64::new(size),
        }))
    }
}

#[derive(Default)]
pub(super) struct Cache {
    modules: FxHashMap<Source, wgpu::ShaderModule>,
    pipelines: FxHashMap<Key, CachedPipeline>,
    chunk: Weak<Chunk>,
    sampler: Option<wgpu::Sampler>,
    #[cfg(test)]
    sampler_creations: usize,
}

struct Draw {
    chunk: Rc<Chunk>,
    pipeline: wgpu::RenderPipeline,
    group: wgpu::BindGroup,
    count: u32,
}

impl WgpuRenderer {
    pub fn paint_custom(
        &mut self,
        scene: &mut Scene,
        pass: CustomPass<'_>,
        input: Option<&wgpu::TextureView>,
    ) -> Result<()> {
        self.core_mut()
            .context("renderer unavailable")?
            .paint_custom(scene, pass, input)
    }
}

#[cfg(all(not(target_family = "wasm"), any(test, feature = "headless-renderer")))]
impl WgpuHeadlessRenderer {
    pub fn adapter_info(&self) -> wgpu::AdapterInfo {
        self.context.adapter.get_info()
    }

    pub fn take_scene_texture(&mut self) -> Option<wgpu::TextureView> {
        self.render_target.take().map(|target| target.view)
    }

    pub fn paint_custom(
        &mut self,
        scene: &mut Scene,
        pass: CustomPass<'_>,
        input: Option<&wgpu::TextureView>,
    ) -> Result<()> {
        self.core.paint_custom(scene, pass, input)
    }

    /// Tests share the usual device, and an error on it would fail whichever of them draws next.
    #[cfg(test)]
    pub fn with_own_device() -> Result<Self> {
        let (context, target_format) = WgpuContext::create_headless()?;
        Ok(Self::with_context(context, target_format))
    }

    #[cfg(test)]
    pub fn group_target_frame(&self) -> Vec<(u64, u32, u32)> {
        self.core
            .group_targets
            .last_frame()
            .iter()
            .map(|target| (target.id, target.width, target.height))
            .collect()
    }

    #[cfg(test)]
    pub fn group_target_scratch_bytes(&self) -> u64 {
        self.core.group_targets.last_frame_bytes()
    }

    #[cfg(test)]
    pub fn hold_group_target_retirement(&mut self) {
        self.core.group_targets.hold_retirement();
    }

    #[cfg(test)]
    pub fn retire_group_targets(&mut self) -> anyhow::Result<()> {
        self.core
            .group_targets
            .reclaim(&self.core.resources.device, true)
    }

    #[cfg(test)]
    pub fn instance_data_capacity(&self) -> u64 {
        self.core.instance_data_capacity
    }

    #[cfg(test)]
    pub fn instance_data_reallocation_count(&self) -> u64 {
        self.core.instance_data_reallocations
    }

    #[cfg(test)]
    pub fn path_scratch_capacity_bytes(&self) -> usize {
        self.core.path_scratch.allocated_bytes()
    }

    #[cfg(test)]
    pub fn depth_texture_bytes(&self) -> u64 {
        self.core.depth_texture.as_ref().map_or(0, |depth| {
            let bytes_per_pixel = match depth.texture.format() {
                wgpu::TextureFormat::Depth16Unorm => 2,
                wgpu::TextureFormat::Depth32Float => 4,
                format => panic!("unexpected depth texture format: {format:?}"),
            };
            u64::from(depth.texture.width()) * u64::from(depth.texture.height()) * bytes_per_pixel
        })
    }

    #[cfg(test)]
    pub fn cached_group_target_count(&self) -> usize {
        self.core.group_targets.cached_target_count()
    }

    #[cfg(test)]
    pub fn release_surface_attachments(&mut self) {
        self.core.release_surface_attachments();
    }
}

impl WgpuRendererCore {
    fn paint_custom(
        &mut self,
        scene: &mut Scene,
        pass: CustomPass<'_>,
        input: Option<&wgpu::TextureView>,
    ) -> Result<()> {
        anyhow::ensure!(
            (1..1024).contains(&pass.uniforms.len()) && pass.vertices.len() < 1024,
            "invalid inline data"
        );
        // The bounds become the viewport, and wgpu fails the whole frame over a larger one.
        let max_size = self.max_texture_size as f32;
        anyhow::ensure!(
            pass.bounds.size.width.0 <= max_size && pass.bounds.size.height.0 <= max_size,
            "custom pass bounds exceed the maximum size of {max_size}"
        );
        let device = &self.resources.device;
        let format = self.target_format;
        let key = Key(pass.vertex, pass.fragment, format, pass.source);
        let cached = self.custom.pipelines.get(&key);
        let uniforms = bytemuck::cast_slice::<_, u8>(pass.uniforms);
        let vertices = bytemuck::cast_slice::<_, u8>(pass.vertices);
        let alignment =
            u64::from(device.limits().min_uniform_buffer_offset_alignment).max(wgpu::MAP_ALIGNMENT);
        let vertex_offset = (uniforms.len() as u64).next_multiple_of(alignment);
        let size = vertex_offset + vertices.len() as u64;
        let current = self.custom.chunk.upgrade().filter(|chunk| {
            chunk
                .next
                .get()
                .is_some_and(|start| start + size <= chunk.buffer.size())
        });

        // Only a previously bound chunk and the exact validated buffer sizes
        // leave no new resources or layout checks. Always validate textures.
        #[cfg(not(target_family = "wasm"))]
        let shape = input.is_none().then_some((uniforms.len(), vertices.len()));
        #[cfg(not(target_family = "wasm"))]
        let error_scope =
            (current.is_none() || shape.is_none() || cached.and_then(|p| p.inline_shape) != shape)
                .then(|| device.push_error_scope(wgpu::ErrorFilter::Validation));

        let mut new_module = None;
        let mut new_pipeline = None;
        let pipeline = cached.unwrap_or_else(|| {
            let module = self.custom.modules.get(pass.source).unwrap_or_else(|| {
                new_module.insert(device.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some(pass.fragment),
                    source: wgpu::ShaderSource::Wgsl(pass.source.into()),
                }))
            });
            let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(pass.fragment),
                layout: None,
                vertex: wgpu::VertexState {
                    module,
                    entry_point: Some(pass.vertex),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module,
                    entry_point: Some(pass.fragment),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: Default::default(),
                }),
                primitive: Default::default(),
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: DEPTH32_FORMAT,
                    depth_write_enabled: Some(false),
                    depth_compare: Some(wgpu::CompareFunction::Greater),
                    stencil: Default::default(),
                    bias: Default::default(),
                }),
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            });
            new_pipeline.insert(CachedPipeline {
                layout: pipeline.get_bind_group_layout(0),
                pipeline,
                #[cfg(not(target_family = "wasm"))]
                inline_shape: shape,
            })
        });

        let chunk = current.unwrap_or_else(|| {
            Rc::new(Chunk {
                buffer: device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some(pass.fragment),
                    size: (8 * 1024).max(size),
                    usage: wgpu::BufferUsages::UNIFORM,
                    mapped_at_creation: true,
                }),
                next: Cell::new(Some(0)),
            })
        });
        let start = chunk.next.get().unwrap();
        chunk
            .next
            .set(Some(start + size.next_multiple_of(alignment)));
        let mut entries: smallvec::SmallVec<[wgpu::BindGroupEntry<'_>; 4]> =
            smallvec::SmallVec::new();
        entries.push(wgpu::BindGroupEntry {
            binding: 0,
            resource: chunk.write(start, uniforms)?,
        });
        if let Some(view) = input {
            if self.custom.sampler.is_none() {
                #[cfg(test)]
                {
                    self.custom.sampler_creations += 1;
                }
                self.custom.sampler = Some(device.create_sampler(&wgpu::SamplerDescriptor {
                    label: Some("custom_pass_sampler"),
                    mag_filter: wgpu::FilterMode::Linear,
                    min_filter: wgpu::FilterMode::Linear,
                    ..Default::default()
                }));
            }
            entries.push(wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(view),
            });
            if let Some(sampler) = self.custom.sampler.as_ref() {
                entries.push(wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(sampler),
                });
            }
        }
        if !pass.vertices.is_empty() {
            entries.push(wgpu::BindGroupEntry {
                binding: 3,
                resource: chunk.write(start + vertex_offset, vertices)?,
            });
        }
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(pass.fragment),
            layout: &pipeline.layout,
            entries: &entries,
        });
        drop(entries);
        #[cfg(not(target_family = "wasm"))]
        if let Some(scope) = error_scope
            && let Some(error) = gpui::block_on(scope.pop())
        {
            anyhow::bail!("invalid custom pass: {error}");
        }
        let pipeline = pipeline.pipeline.clone();
        if let Some(module) = new_module {
            self.custom.modules.insert(pass.source, module);
        }
        if let Some(new_pipeline) = new_pipeline {
            self.custom.pipelines.insert(key, new_pipeline);
        }
        self.custom.chunk = Rc::downgrade(&chunk);
        let data = Rc::new(Draw {
            chunk,
            pipeline,
            group,
            count: pass.vertex_count,
        });
        scene.insert_primitive(PaintCustom {
            order: 0,
            bounds: pass.bounds,
            content_mask: pass.content_mask,
            reads_target: false,
            data,
        });
        Ok(())
    }
}

pub(super) fn draw(
    batch: &[PaintCustom],
    pass: &mut wgpu::RenderPass<'_>,
    size: Size<DevicePixels>,
    depth: f32,
    damage: Option<(u32, u32, u32, u32)>,
) {
    let (width, height) = (size.width.0 as u32, size.height.0 as u32);
    for item in batch {
        let Some(draw) = item.data.downcast_ref::<Draw>() else {
            continue;
        };
        let Some([x, y, w, h]) = item.scissor(width, height) else {
            continue;
        };
        let (x, y, w, h) = if let Some((damage_x, damage_y, damage_width, damage_height)) = damage {
            let left = x.max(damage_x);
            let top = y.max(damage_y);
            let right = (x + w).min(damage_x + damage_width);
            let bottom = (y + h).min(damage_y + damage_height);
            if left >= right || top >= bottom {
                continue;
            }
            (left, top, right - left, bottom - top)
        } else {
            (x, y, w, h)
        };
        let b = item.bounds;
        pass.set_scissor_rect(x, y, w, h);
        pass.set_viewport(
            b.origin.x.0,
            b.origin.y.0,
            b.size.width.0,
            b.size.height.0,
            depth,
            depth,
        );
        if draw.chunk.next.take().is_some() {
            draw.chunk.buffer.unmap();
        }
        pass.set_pipeline(&draw.pipeline);
        pass.set_bind_group(0, &draw.group, &[]);
        pass.draw(0..draw.count, 0..1);
    }
    pass.set_scissor_rect(0, 0, width, height);
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;
    use gpui::{ContentMask, PlatformHeadlessRenderer as _, Scene};

    const SOLID_SHADER: &str = "
            @group(0) @binding(0) var<uniform> color: vec4<f32>;

            @vertex
            fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
                let positions = array<vec2<f32>, 3>(
                    vec2<f32>(-1.0, -1.0),
                    vec2<f32>(3.0, -1.0),
                    vec2<f32>(-1.0, 3.0),
                );
                return vec4<f32>(positions[index], 0.0, 1.0);
            }

            @fragment
            fn fragment() -> @location(0) vec4<f32> {
                return color;
            }

            @group(0) @binding(3) var<uniform> factor: vec4<f32>;

            @fragment
            fn tinted() -> @location(0) vec4<f32> {
                return color * factor;
            }
        ";

    #[test]
    fn custom_passes_keep_inline_data_across_chunks_and_redraws() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let mut scene = Scene::default();
        let size = gpui::size(DevicePixels(128), DevicePixels(1));
        for x in 0..128 {
            let bounds = Bounds {
                origin: gpui::point(ScaledPixels(x as f32), ScaledPixels(0.)),
                size: gpui::size(ScaledPixels(1.), ScaledPixels(1.)),
            };
            let mut color = [0.; 64];
            color[1] = (x % 2) as f32;
            color[3] = 1.;
            let pass = |fragment, uniforms, vertices| CustomPass {
                bounds,
                content_mask: ContentMask { bounds },
                source: SOLID_SHADER,
                vertex: "vertex",
                fragment,
                uniforms,
                vertices,
                vertex_count: 3,
            };
            if x == 2 {
                assert!(
                    renderer
                        .paint_custom(&mut scene, pass("fragment", &[1.], &[]), None)
                        .is_err()
                );
                assert!(
                    renderer
                        .paint_custom(&mut scene, pass("tinted", &color, &[]), None)
                        .is_err()
                );
            }
            let item = if x % 3 == 0 {
                pass("tinted", &color, &[0., 0., 0., 1.])
            } else {
                pass("fragment", &color, &[])
            };
            renderer.paint_custom(&mut scene, item, None)?;
        }
        assert_eq!(renderer.core.custom.modules.len(), 1);
        assert_eq!(renderer.core.custom.pipelines.len(), 2);
        scene.finish();
        let image = renderer.render_scene_to_image(&scene, size)?;
        for (x, pixel) in image.pixels().iter().enumerate() {
            let green = if x % 2 == 1 && x % 3 != 0 { 255 } else { 0 };
            assert_eq!(*pixel, [0, green, 0, 255]);
        }
        assert_eq!(renderer.render_scene_to_image(&scene, size)?, image);
        Ok(())
    }

    #[test]
    fn custom_pass_caches_linear_sampler_across_draws() -> anyhow::Result<()> {
        const TEXTURED_SHADER: &str = "
            @group(0) @binding(0) var<uniform> tint: vec4<f32>;
            @group(0) @binding(1) var tex: texture_2d<f32>;
            @group(0) @binding(2) var samp: sampler;

            @vertex
            fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
                let positions = array<vec2<f32>, 3>(
                    vec2<f32>(-1.0, -1.0),
                    vec2<f32>(3.0, -1.0),
                    vec2<f32>(-1.0, 3.0),
                );
                return vec4<f32>(positions[index], 0.0, 1.0);
            }

            @fragment
            fn fragment() -> @location(0) vec4<f32> {
                return textureSample(tex, samp, vec2<f32>(0.5, 0.5)) * tint;
            }
        ";

        let mut renderer = WgpuHeadlessRenderer::new()?;
        let bounds = Bounds {
            origin: Default::default(),
            size: gpui::size(ScaledPixels(8.), ScaledPixels(8.)),
        };
        let target_size = gpui::size(DevicePixels(8), DevicePixels(8));

        let mut solid_scene = Scene::default();
        renderer.paint_custom(
            &mut solid_scene,
            CustomPass {
                bounds,
                content_mask: ContentMask { bounds },
                source: SOLID_SHADER,
                vertex: "vertex",
                fragment: "fragment",
                uniforms: &[1., 0., 0., 1.],
                vertices: &[],
                vertex_count: 3,
            },
            None,
        )?;
        solid_scene.finish();
        let _ = renderer.render_scene_to_image(&solid_scene, target_size)?;
        assert!(renderer.core.custom.sampler.is_none());
        assert_eq!(renderer.core.custom.sampler_creations, 0);

        let texture = renderer
            .core
            .resources
            .device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("custom_pass_test_input"),
                size: wgpu::Extent3d {
                    width: 4,
                    height: 4,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
        let pixels = [0u8, 255, 0, 255].repeat(16);
        renderer.core.resources.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(16),
                rows_per_image: Some(4),
            },
            wgpu::Extent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 1,
            },
        );
        let input_view = texture.create_view(&Default::default());

        for _ in 0..2 {
            let mut scene = Scene::default();
            renderer.paint_custom(
                &mut scene,
                CustomPass {
                    bounds,
                    content_mask: ContentMask { bounds },
                    source: TEXTURED_SHADER,
                    vertex: "vertex",
                    fragment: "fragment",
                    uniforms: &[1., 1., 1., 1.],
                    vertices: &[],
                    vertex_count: 3,
                },
                Some(&input_view),
            )?;
            scene.finish();
            let image = renderer.render_scene_to_image(&scene, target_size)?;
            assert_eq!(image.pixels()[0], [0, 255, 0, 255]);
        }

        assert!(renderer.core.custom.sampler.is_some());
        assert_eq!(renderer.core.custom.sampler_creations, 1);
        assert_eq!(renderer.core.custom.pipelines.len(), 2);
        Ok(())
    }
}
