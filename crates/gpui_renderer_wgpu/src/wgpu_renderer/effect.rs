//! Runs [`gpui::BackdropEffect`]s: copies the frame below each effect, then runs its compute and draw steps.

use super::*;
use gpui::{
    EffectBinding, EffectBlend, EffectContents, EffectFormat, EffectImage, EffectShader,
    EffectStep, EffectTarget, EffectTexture, PlacedEffect, effect_scissor,
};
use std::rc::Weak;
use wgpu::util::DeviceExt;

/// Temporary textures that the latest effects didn't use are dropped while all of them together take more than this.
const POOL_BYTES: u64 = 128 << 20;
/// How many frames a temporary texture survives without being used.
const IDLE_FRAMES: u64 = 2;

type DrawKey = (
    *const u8,
    &'static str,
    &'static str,
    EffectBlend,
    wgpu::TextureFormat,
    Vec<wgpu::BindGroupLayoutEntry>,
);
type ComputeKey = (*const u8, &'static str, Vec<wgpu::BindGroupLayoutEntry>);

/// GPU objects for backdrop effects, reused across frames.
pub(super) struct Effects {
    /// Whether the device can run compute shaders that write textures.
    supported: bool,
    vertex_storage: bool,
    warned_unsupported: bool,
    warned_unreadable: bool,
    modules: FxHashMap<*const u8, Result<wgpu::ShaderModule, String>>,
    draws: FxHashMap<DrawKey, Result<wgpu::RenderPipeline, String>>,
    computes: FxHashMap<ComputeKey, Result<wgpu::ComputePipeline, String>>,
    sampler: Option<wgpu::Sampler>,
    /// A copy of the frame. Only the parts below effects are kept up to date.
    snapshot: Option<wgpu::Texture>,
    pool: Vec<PooledTexture>,
    pool_bytes_limit: u64,
    images: FxHashMap<*const EffectImage, CachedImage>,
    frame: u64,
    run: u64,
}

struct PooledTexture {
    description: EffectTexture,
    texture: wgpu::Texture,
    in_use: bool,
    last_used: u64,
    last_run: u64,
}

struct CachedImage {
    owner: Weak<EffectImage>,
    texture: wgpu::Texture,
}

/// The frame that effects read and draw to.
pub(super) struct Frame<'a> {
    pub texture: &'a wgpu::Texture,
    pub view: &'a wgpu::TextureView,
    /// The format of `view`.
    pub view_format: wgpu::TextureFormat,
}

/// The state of one effect while a group of effects runs.
struct Run<'a> {
    placed: &'a PlacedEffect,
    textures: Vec<wgpu::Texture>,
    pool_indices: Vec<usize>,
    next: usize,
    /// The part of the frame that changed since it was last copied to the snapshot.
    stale: Option<Bounds<ScaledPixels>>,
}

impl Run<'_> {
    fn step(&self) -> Option<&EffectStep> {
        self.placed.effect.steps.get(self.next)
    }

    fn waits_for_copy(&self, step: &EffectStep) -> bool {
        step.reads_frame() && self.stale.is_some()
    }
}

/// What a step's bindings can refer to.
struct Sources<'a> {
    descriptions: &'a [EffectTexture],
    textures: &'a [wgpu::Texture],
    snapshot: Option<&'a wgpu::Texture>,
    /// The image that the steps belong to.
    image: Option<(EffectTexture, &'a wgpu::Texture)>,
}

enum Resource {
    Texture(wgpu::TextureView),
    Sampler(wgpu::Sampler),
    Buffer(wgpu::Buffer),
}

/// Splits effects that follow each other into groups in which no effect reads what another draws.
pub(super) fn groups<'a>(effects: &[&'a PlacedEffect]) -> Vec<Vec<&'a PlacedEffect>> {
    let mut groups: Vec<Vec<&PlacedEffect>> = Vec::new();
    for &placed in effects {
        let bounds = &placed.effect.bounds;
        match groups.last_mut() {
            Some(group)
                if group
                    .iter()
                    .all(|other| !other.effect.bounds.intersects(bounds)) =>
            {
                group.push(placed)
            }
            _ => groups.push(vec![placed]),
        }
    }
    groups
}

impl Effects {
    pub(super) fn new(adapter: &wgpu::Adapter, device: &wgpu::Device) -> Self {
        let flags = adapter.get_downlevel_capabilities().flags;
        let limits = device.limits();
        Self {
            // The limits are checked too because a WebGL2-limited device has no compute even if the adapter does.
            supported: flags.contains(wgpu::DownlevelFlags::COMPUTE_SHADERS)
                && limits.max_compute_workgroups_per_dimension > 0
                && limits.max_storage_textures_per_shader_stage > 0,
            vertex_storage: flags.contains(wgpu::DownlevelFlags::VERTEX_STORAGE),
            warned_unsupported: false,
            warned_unreadable: false,
            modules: Default::default(),
            draws: Default::default(),
            computes: Default::default(),
            sampler: None,
            snapshot: None,
            pool: Vec::new(),
            pool_bytes_limit: POOL_BYTES,
            images: Default::default(),
            frame: 0,
            run: 0,
        }
    }

    /// Whether effects can be drawn over a frame with `usage`.
    pub(super) fn supports(&self, usage: wgpu::TextureUsages) -> bool {
        self.supported && usage.contains(wgpu::TextureUsages::COPY_SRC)
    }

    /// Whether effects can be drawn over `frame`. Says why not, once.
    pub(super) fn usable(&mut self, frame: &wgpu::Texture) -> bool {
        if !self.supported {
            if !std::mem::replace(&mut self.warned_unsupported, true) {
                log::warn!("the GPU has no compute shaders, so backdrop effects are not drawn");
            }
            return false;
        }
        if !self.supports(frame.usage()) {
            if !std::mem::replace(&mut self.warned_unreadable, true) {
                log::error!("the frame can't be read, so backdrop effects are not drawn");
            }
            return false;
        }
        true
    }

    pub(super) fn begin_frame(
        &mut self,
        device: &wgpu::Device,
        has_effects: bool,
        frame_to_read: Option<&wgpu::Texture>,
    ) {
        self.frame += 1;
        let frame = self.frame;
        self.pool
            .retain(|pooled| pooled.last_used + IDLE_FRAMES >= frame);
        if self.pool.is_empty() {
            self.pool.shrink_to_fit();
        }
        for pooled in &mut self.pool {
            // A frame that failed may not have returned its textures.
            pooled.in_use = false;
        }
        self.images
            .retain(|_, image| image.owner.strong_count() > 0);
        if !has_effects {
            self.trim(None);
        }
        if let Some(frame) = frame_to_read {
            self.ensure_snapshot(device, frame);
        } else {
            self.snapshot = None;
        }
    }

    /// Drops the textures that are only needed while a frame is drawn.
    pub(super) fn release_temporaries(&mut self) {
        self.pool.clear();
        self.pool.shrink_to_fit();
        self.snapshot = None;
    }

    /// Forgets the images, whose steps may sit in an encoder that was never submitted.
    pub(super) fn discard_images(&mut self) {
        self.images.clear();
    }

    /// Runs effects that don't overlap. Steps of the same kind share a pass.
    pub(super) fn run(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        frame: &Frame<'_>,
        group: &[&PlacedEffect],
    ) -> Result<()> {
        self.run += 1;
        let snapshot = self.snapshot.clone();
        let mut runs = Vec::new();
        for placed in group {
            let effect = &placed.effect;
            let prepared = self
                .prepare(
                    device,
                    queue,
                    encoder,
                    frame.view_format,
                    &effect.textures,
                    None,
                    &effect.steps,
                )
                .and_then(|()| self.allocate(device, &effect.textures));
            match prepared {
                Ok((textures, pool_indices)) => runs.push(Run {
                    placed,
                    textures,
                    pool_indices,
                    next: 0,
                    stale: Some(effect.bounds),
                }),
                Err(error) => log::error!("skipping a backdrop effect: {error:#}"),
            }
        }
        let mut result = Ok(());
        while runs.iter().any(|run| run.step().is_some()) {
            if let Some(snapshot) = &snapshot {
                copy_stale_areas(encoder, frame.texture, snapshot, &mut runs);
            }
            if let Err(error) = self
                .run_computes(device, encoder, snapshot.as_ref(), &mut runs)
                .and_then(|()| {
                    self.run_offscreen_draws(device, encoder, snapshot.as_ref(), &mut runs)
                })
                .and_then(|()| {
                    self.run_frame_draws(device, encoder, frame, snapshot.as_ref(), &mut runs)
                })
            {
                result = Err(error);
                break;
            }
        }
        for index in runs.iter().flat_map(|run| &run.pool_indices) {
            self.pool[*index].in_use = false;
        }
        self.trim(Some(self.run));
        result
    }

    fn trim(&mut self, protected_run: Option<u64>) {
        let mut bytes: u64 = self
            .pool
            .iter()
            .map(|pooled| texture_bytes(pooled.description))
            .sum();
        while bytes > self.pool_bytes_limit {
            let oldest = self
                .pool
                .iter()
                .enumerate()
                .filter(|(_, pooled)| !pooled.in_use && Some(pooled.last_run) != protected_run)
                .min_by_key(|(_, pooled)| pooled.last_run);
            let Some((index, _)) = oldest else {
                break;
            };
            bytes -= texture_bytes(self.pool.swap_remove(index).description);
        }
    }

    fn ensure_snapshot(&mut self, device: &wgpu::Device, frame: &wgpu::Texture) {
        // Copies may differ in sRGB-ness, and reads must not decode: the shaders work on the stored values.
        let format = frame.format().remove_srgb_suffix();
        if let Some(snapshot) = &self.snapshot
            && snapshot.size() == frame.size()
            && snapshot.format() == format
        {
            return;
        }
        let snapshot = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("effect_snapshot"),
            size: frame.size(),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        self.snapshot = Some(snapshot);
    }

    fn allocate(
        &mut self,
        device: &wgpu::Device,
        descriptions: &[EffectTexture],
    ) -> Result<(Vec<wgpu::Texture>, Vec<usize>)> {
        for description in descriptions {
            check_texture(device, description)?;
        }
        let mut textures = Vec::with_capacity(descriptions.len());
        let mut indices = Vec::with_capacity(descriptions.len());
        for description in descriptions {
            let free = self
                .pool
                .iter()
                .position(|pooled| !pooled.in_use && pooled.description == *description);
            let index = free.unwrap_or_else(|| {
                let mut usage =
                    wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT;
                if description.format != EffectFormat::R8Unorm {
                    usage |= wgpu::TextureUsages::STORAGE_BINDING;
                }
                self.pool.push(PooledTexture {
                    description: *description,
                    texture: new_texture(device, description, usage),
                    in_use: false,
                    last_used: 0,
                    last_run: 0,
                });
                self.pool.len() - 1
            });
            let pooled = &mut self.pool[index];
            pooled.in_use = true;
            pooled.last_used = self.frame;
            pooled.last_run = self.run;
            textures.push(pooled.texture.clone());
            indices.push(index);
        }
        Ok((textures, indices))
    }

    /// Checks `steps` and builds the pipelines and images that they need, so that encoding them can't fail.
    #[expect(clippy::too_many_arguments)]
    fn prepare(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        frame_format: wgpu::TextureFormat,
        textures: &[EffectTexture],
        image: Option<EffectTexture>,
        steps: &[EffectStep],
    ) -> Result<()> {
        for step in steps {
            for binding in step.bindings() {
                match binding {
                    EffectBinding::Image(image) => {
                        self.prepare_image(device, queue, encoder, frame_format, image)?;
                    }
                    EffectBinding::Uniform(values) => anyhow::ensure!(
                        size_of_val(&**values) as u64
                            <= device.limits().max_uniform_buffer_binding_size,
                        "an effect uniform is too large"
                    ),
                    _ => {}
                }
            }
            let entries = self.layout(step, textures, image)?;
            let target_format = match step.target() {
                EffectTarget::Frame => frame_format,
                EffectTarget::Texture { index, mip } => {
                    let description = textures.get(index).context("no such effect texture")?;
                    anyhow::ensure!(mip < description.mip_levels, "no such mip level");
                    texture_format(description.format)
                }
                EffectTarget::Image => texture_format(image.context("no image to draw to")?.format),
            };
            match step {
                EffectStep::Compute { shader, entry, .. } => {
                    anyhow::ensure!(
                        step.target() != EffectTarget::Frame,
                        "the frame can't be a storage texture"
                    );
                    self.compute_pipeline(device, shader, entry, entries)?;
                }
                EffectStep::Draw {
                    shader,
                    vertex,
                    fragment,
                    blend,
                    target,
                    area,
                    ..
                } => {
                    anyhow::ensure!(
                        *target != EffectTarget::Frame || area.is_some(),
                        "a draw to the frame needs an area"
                    );
                    self.draw_pipeline(
                        device,
                        shader,
                        vertex,
                        fragment,
                        *blend,
                        target_format,
                        entries,
                    )?;
                }
            }
        }
        Ok(())
    }

    fn prepare_image(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        frame_format: wgpu::TextureFormat,
        image: &Rc<EffectImage>,
    ) -> Result<()> {
        let key = Rc::as_ptr(image);
        if self.images.contains_key(&key) {
            return Ok(());
        }
        let description = image.texture;
        check_texture(device, &description)?;
        let texture = match &image.contents {
            EffectContents::Pixels(pixels) => {
                let [width, height] = description.size;
                let bytes_per_row = width * description.format.bytes_per_texel();
                anyhow::ensure!(
                    pixels.len() == bytes_per_row as usize * height as usize,
                    "an effect image has {} bytes, but its size is {width}x{height}",
                    pixels.len()
                );
                let description = EffectTexture {
                    mip_levels: 1,
                    ..description
                };
                let texture = new_texture(
                    device,
                    &description,
                    wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                );
                queue.write_texture(
                    texture.as_image_copy(),
                    pixels,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(bytes_per_row),
                        rows_per_image: Some(height),
                    },
                    texture.size(),
                );
                texture
            }
            EffectContents::Steps { textures, steps } => {
                anyhow::ensure!(
                    steps
                        .iter()
                        .all(|step| !step.reads_frame() && step.target() != EffectTarget::Frame),
                    "an effect image can't use the frame"
                );
                self.prepare(
                    device,
                    queue,
                    encoder,
                    frame_format,
                    textures,
                    Some(description),
                    steps,
                )?;
                let mut usage =
                    wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT;
                if description.format != EffectFormat::R8Unorm {
                    usage |= wgpu::TextureUsages::STORAGE_BINDING;
                }
                let texture = new_texture(device, &description, usage);
                let (allocated, indices) = self.allocate(device, textures)?;
                let sources = Sources {
                    descriptions: textures,
                    textures: &allocated,
                    snapshot: None,
                    image: Some((description, &texture)),
                };
                for step in steps {
                    match step {
                        EffectStep::Compute { .. } => {
                            let mut pass = encoder.begin_compute_pass(&Default::default());
                            self.encode_compute(device, &mut pass, step, &sources)?;
                        }
                        EffectStep::Draw { .. } => {
                            self.draw_offscreen(device, encoder, step, &sources)?;
                        }
                    }
                }
                for index in indices {
                    self.pool[index].in_use = false;
                }
                texture
            }
        };
        self.images.insert(
            key,
            CachedImage {
                owner: Rc::downgrade(image),
                texture,
            },
        );
        Ok(())
    }

    /// The bind group layout of a step. It is explicit because an automatic one leaves out the bindings that an entry
    /// point doesn't use, and then the step's resources don't match it.
    fn layout(
        &self,
        step: &EffectStep,
        textures: &[EffectTexture],
        image: Option<EffectTexture>,
    ) -> Result<Vec<wgpu::BindGroupLayoutEntry>> {
        let compute = matches!(step, EffectStep::Compute { .. });
        let format_of = |index: usize| -> Result<EffectFormat> {
            Ok(textures
                .get(index)
                .context("no such effect texture")?
                .format)
        };
        let sampled = |format: EffectFormat| wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float {
                filterable: format != EffectFormat::R32Float,
            },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        };
        let buffer = |ty| wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: false,
            min_binding_size: None,
        };
        step.bindings()
            .iter()
            .enumerate()
            .map(|(binding, resource)| {
                let ty = match resource {
                    // The frame's formats are all filterable.
                    EffectBinding::Frame => sampled(EffectFormat::Rgba8Unorm),
                    EffectBinding::Texture(index) => sampled(format_of(*index)?),
                    EffectBinding::TextureMip(index, mip) => {
                        let description = textures.get(*index).context("no such effect texture")?;
                        anyhow::ensure!(*mip < description.mip_levels, "no such mip level");
                        sampled(description.format)
                    }
                    EffectBinding::Image(image) => sampled(image.texture.format),
                    EffectBinding::LinearSampler => {
                        wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering)
                    }
                    EffectBinding::Uniform(_) => buffer(wgpu::BufferBindingType::Uniform),
                    EffectBinding::Storage(_) => {
                        buffer(wgpu::BufferBindingType::Storage { read_only: true })
                    }
                    EffectBinding::Target => {
                        anyhow::ensure!(compute, "only compute steps can write a storage texture");
                        let format = match step.target() {
                            EffectTarget::Texture { index, .. } => format_of(index)?,
                            EffectTarget::Image => image.context("no image to write")?.format,
                            EffectTarget::Frame => {
                                anyhow::bail!("the frame can't be a storage texture")
                            }
                        };
                        anyhow::ensure!(
                            format != EffectFormat::R8Unorm,
                            "an R8Unorm texture can't be written by a step"
                        );
                        wgpu::BindingType::StorageTexture {
                            access: wgpu::StorageTextureAccess::WriteOnly,
                            format: texture_format(format),
                            view_dimension: wgpu::TextureViewDimension::D2,
                        }
                    }
                };
                let visibility = if compute {
                    wgpu::ShaderStages::COMPUTE
                } else if matches!(ty, wgpu::BindingType::Buffer { ty, .. }
                    if ty == wgpu::BufferBindingType::Uniform || self.vertex_storage)
                {
                    wgpu::ShaderStages::VERTEX_FRAGMENT
                } else {
                    wgpu::ShaderStages::FRAGMENT
                };
                Ok(wgpu::BindGroupLayoutEntry {
                    binding: binding as u32,
                    visibility,
                    ty,
                    count: None,
                })
            })
            .collect()
    }

    fn run_computes(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        snapshot: Option<&wgpu::Texture>,
        runs: &mut [Run<'_>],
    ) -> Result<()> {
        let is_ready = |run: &Run<'_>| {
            run.step().is_some_and(|step| {
                matches!(step, EffectStep::Compute { .. }) && !run.waits_for_copy(step)
            })
        };
        if !runs.iter().any(is_ready) {
            return Ok(());
        }
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("effect_compute"),
            timestamp_writes: None,
        });
        for run in runs {
            while is_ready(run) {
                let Some(step) = run.step() else { break };
                let sources = Sources {
                    descriptions: &run.placed.effect.textures,
                    textures: &run.textures,
                    snapshot,
                    image: None,
                };
                self.encode_compute(device, &mut pass, step, &sources)?;
                run.next += 1;
            }
        }
        Ok(())
    }

    fn encode_compute(
        &mut self,
        device: &wgpu::Device,
        pass: &mut wgpu::ComputePass<'_>,
        step: &EffectStep,
        sources: &Sources<'_>,
    ) -> Result<()> {
        let EffectStep::Compute {
            shader,
            entry,
            workgroups,
            ..
        } = step
        else {
            anyhow::bail!("not a compute step");
        };
        let entries = self.layout(
            step,
            sources.descriptions,
            sources.image.map(|image| image.0),
        )?;
        let pipeline = self.compute_pipeline(device, shader, entry, entries)?;
        let bind_group =
            self.bind_group(device, step, &pipeline.get_bind_group_layout(0), sources)?;
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bind_group, &[]);
        pass.dispatch_workgroups(workgroups[0], workgroups[1], 1);
        Ok(())
    }

    fn run_offscreen_draws(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        snapshot: Option<&wgpu::Texture>,
        runs: &mut [Run<'_>],
    ) -> Result<()> {
        for run in runs {
            while let Some(step) = run.step()
                && matches!(step, EffectStep::Draw { .. })
                && step.target() != EffectTarget::Frame
                && !run.waits_for_copy(step)
            {
                let sources = Sources {
                    descriptions: &run.placed.effect.textures,
                    textures: &run.textures,
                    snapshot,
                    image: None,
                };
                self.draw_offscreen(device, encoder, step, &sources)?;
                run.next += 1;
            }
        }
        Ok(())
    }

    fn draw_offscreen(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        step: &EffectStep,
        sources: &Sources<'_>,
    ) -> Result<()> {
        let EffectStep::Draw { target, area, .. } = step else {
            anyhow::bail!("not a draw");
        };
        let (texture, mip) = match target {
            EffectTarget::Texture { index, mip } => (
                sources
                    .textures
                    .get(*index)
                    .context("no such effect texture")?,
                *mip,
            ),
            EffectTarget::Image => (sources.image.context("no image to draw to")?.1, 0),
            EffectTarget::Frame => anyhow::bail!("not an offscreen draw"),
        };
        let view = mip_view(texture, mip);
        let load = match area {
            Some(_) => wgpu::LoadOp::Load,
            None => wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
        };
        let mut pass = effect_render_pass(encoder, &view, load);
        let width = (texture.width() >> mip).max(1);
        let height = (texture.height() >> mip).max(1);
        let scissor = match area {
            Some(area) => effect_scissor(*area, None, width, height),
            None => Some([0, 0, width, height]),
        };
        match scissor {
            Some(scissor) => {
                self.encode_draw(device, &mut pass, step, texture.format(), scissor, sources)
            }
            None => Ok(()),
        }
    }

    fn run_frame_draws(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        frame: &Frame<'_>,
        snapshot: Option<&wgpu::Texture>,
        runs: &mut [Run<'_>],
    ) -> Result<()> {
        let is_ready = |run: &Run<'_>| {
            run.step().is_some_and(|step| {
                step.target() == EffectTarget::Frame && !run.waits_for_copy(step)
            })
        };
        if !runs.iter().any(is_ready) {
            return Ok(());
        }
        let mut pass = effect_render_pass(encoder, frame.view, wgpu::LoadOp::Load);
        for run in runs {
            while is_ready(run) {
                let Some(step) = run.step() else { break };
                let EffectStep::Draw {
                    area: Some(area), ..
                } = step
                else {
                    anyhow::bail!("only draws with an area can target the frame");
                };
                let area = *area;
                let scissor = effect_scissor(
                    area,
                    Some(&run.placed.clip),
                    frame.texture.width(),
                    frame.texture.height(),
                );
                if let Some(scissor) = scissor {
                    let sources = Sources {
                        descriptions: &run.placed.effect.textures,
                        textures: &run.textures,
                        snapshot,
                        image: None,
                    };
                    self.encode_draw(
                        device,
                        &mut pass,
                        step,
                        frame.view_format,
                        scissor,
                        &sources,
                    )?;
                    run.stale = Some(run.stale.map_or(area, |stale| stale.union(&area)));
                }
                run.next += 1;
            }
        }
        Ok(())
    }

    fn encode_draw(
        &mut self,
        device: &wgpu::Device,
        pass: &mut wgpu::RenderPass<'_>,
        step: &EffectStep,
        format: wgpu::TextureFormat,
        [x, y, width, height]: [u32; 4],
        sources: &Sources<'_>,
    ) -> Result<()> {
        let EffectStep::Draw {
            shader,
            vertex,
            fragment,
            blend,
            vertices,
            ..
        } = step
        else {
            anyhow::bail!("not a draw");
        };
        let entries = self.layout(
            step,
            sources.descriptions,
            sources.image.map(|image| image.0),
        )?;
        let pipeline =
            self.draw_pipeline(device, shader, vertex, fragment, *blend, format, entries)?;
        let bind_group =
            self.bind_group(device, step, &pipeline.get_bind_group_layout(0), sources)?;
        pass.set_pipeline(&pipeline);
        pass.set_scissor_rect(x, y, width, height);
        pass.set_bind_group(0, &bind_group, &[]);
        pass.draw(vertices.clone(), 0..1);
        Ok(())
    }

    fn bind_group(
        &mut self,
        device: &wgpu::Device,
        step: &EffectStep,
        layout: &wgpu::BindGroupLayout,
        sources: &Sources<'_>,
    ) -> Result<wgpu::BindGroup> {
        let resources = step
            .bindings()
            .iter()
            .map(|binding| self.resolve(device, binding, step.target(), sources))
            .collect::<Result<Vec<_>>>()?;
        let entries: Vec<_> = resources
            .iter()
            .enumerate()
            .map(|(binding, resource)| wgpu::BindGroupEntry {
                binding: binding as u32,
                resource: match resource {
                    Resource::Texture(view) => wgpu::BindingResource::TextureView(view),
                    Resource::Sampler(sampler) => wgpu::BindingResource::Sampler(sampler),
                    Resource::Buffer(buffer) => buffer.as_entire_binding(),
                },
            })
            .collect();
        Ok(device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("effect_bind_group"),
            layout,
            entries: &entries,
        }))
    }

    fn resolve(
        &mut self,
        device: &wgpu::Device,
        binding: &EffectBinding,
        target: EffectTarget,
        sources: &Sources<'_>,
    ) -> Result<Resource> {
        let texture = |index: usize| {
            sources
                .textures
                .get(index)
                .context("no such effect texture")
        };
        let all_mips =
            |texture: &wgpu::Texture| Resource::Texture(texture.create_view(&Default::default()));
        // Every draw gets its own buffer: queued writes all land before the frame's commands run.
        let buffer = |contents: &[f32], usage| {
            Resource::Buffer(
                device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("effect_buffer"),
                    contents: bytemuck::cast_slice(contents),
                    usage,
                }),
            )
        };
        Ok(match binding {
            EffectBinding::Frame => {
                all_mips(sources.snapshot.context("the frame isn't available")?)
            }
            EffectBinding::Texture(index) => all_mips(texture(*index)?),
            EffectBinding::TextureMip(index, mip) => {
                Resource::Texture(mip_view(texture(*index)?, *mip))
            }
            EffectBinding::Image(image) => all_mips(
                &self
                    .images
                    .get(&Rc::as_ptr(image))
                    .context("effect image wasn't prepared")?
                    .texture,
            ),
            EffectBinding::Target => match target {
                EffectTarget::Texture { index, mip } => {
                    Resource::Texture(mip_view(texture(index)?, mip))
                }
                EffectTarget::Image => {
                    Resource::Texture(mip_view(sources.image.context("no image to write")?.1, 0))
                }
                EffectTarget::Frame => anyhow::bail!("the frame can't be a storage texture"),
            },
            EffectBinding::LinearSampler => Resource::Sampler(
                self.sampler
                    .get_or_insert_with(|| {
                        device.create_sampler(&wgpu::SamplerDescriptor {
                            label: Some("effect_sampler"),
                            mag_filter: wgpu::FilterMode::Linear,
                            min_filter: wgpu::FilterMode::Linear,
                            mipmap_filter: wgpu::MipmapFilterMode::Linear,
                            ..Default::default()
                        })
                    })
                    .clone(),
            ),
            EffectBinding::Uniform(values) => {
                // A uniform block's size is a multiple of 16 bytes.
                let mut padded = values.to_vec();
                padded.resize(values.len().max(1).next_multiple_of(4), 0.);
                buffer(&padded, wgpu::BufferUsages::UNIFORM)
            }
            EffectBinding::Storage(values) if values.is_empty() => {
                buffer(&[0.], wgpu::BufferUsages::STORAGE)
            }
            EffectBinding::Storage(values) => buffer(values, wgpu::BufferUsages::STORAGE),
        })
    }

    fn module(
        &mut self,
        device: &wgpu::Device,
        shader: &EffectShader,
    ) -> Result<wgpu::ShaderModule> {
        self.modules
            .entry(shader.source.as_ptr())
            .or_insert_with(|| {
                let source = match shader.half_source {
                    Some(half) if device.features().contains(wgpu::Features::SHADER_F16) => half,
                    _ => shader.source,
                };
                checked(device, || {
                    device.create_shader_module(wgpu::ShaderModuleDescriptor {
                        label: Some(shader.label),
                        source: wgpu::ShaderSource::Wgsl(source.into()),
                    })
                })
                .map_err(|error| format!("{}: {error}", shader.label))
            })
            .clone()
            .map_err(anyhow::Error::msg)
    }

    fn compute_pipeline(
        &mut self,
        device: &wgpu::Device,
        shader: &EffectShader,
        entry: &'static str,
        entries: Vec<wgpu::BindGroupLayoutEntry>,
    ) -> Result<wgpu::ComputePipeline> {
        let key = (shader.source.as_ptr(), entry, entries);
        if let Some(pipeline) = self.computes.get(&key) {
            return pipeline.clone().map_err(anyhow::Error::msg);
        }
        let pipeline = self.module(device, shader).and_then(|module| {
            checked(device, || {
                let layout = pipeline_layout(device, &key.2);
                device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some(entry),
                    layout: Some(&layout),
                    module: &module,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    cache: None,
                })
            })
            .map_err(|error| anyhow::anyhow!("{}: {entry}: {error}", shader.label))
        });
        let pipeline = pipeline.map_err(|error| format!("{error:#}"));
        self.computes.insert(key, pipeline.clone());
        pipeline.map_err(anyhow::Error::msg)
    }

    #[expect(clippy::too_many_arguments)]
    fn draw_pipeline(
        &mut self,
        device: &wgpu::Device,
        shader: &EffectShader,
        vertex: &'static str,
        fragment: &'static str,
        blend: EffectBlend,
        format: wgpu::TextureFormat,
        entries: Vec<wgpu::BindGroupLayoutEntry>,
    ) -> Result<wgpu::RenderPipeline> {
        let key = (
            shader.source.as_ptr(),
            vertex,
            fragment,
            blend,
            format,
            entries,
        );
        if let Some(pipeline) = self.draws.get(&key) {
            return pipeline.clone().map_err(anyhow::Error::msg);
        }
        let pipeline = self.module(device, shader).and_then(|module| {
            checked(device, || {
                let layout = pipeline_layout(device, &key.5);
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(fragment),
                    layout: Some(&layout),
                    vertex: wgpu::VertexState {
                        module: &module,
                        entry_point: Some(vertex),
                        buffers: &[],
                        compilation_options: Default::default(),
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &module,
                        entry_point: Some(fragment),
                        targets: &[Some(wgpu::ColorTargetState {
                            format,
                            blend: match blend {
                                EffectBlend::Replace => None,
                                EffectBlend::SourceOver => {
                                    Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING)
                                }
                            },
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                        compilation_options: Default::default(),
                    }),
                    primitive: wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::TriangleStrip,
                        ..Default::default()
                    },
                    depth_stencil: None,
                    multisample: Default::default(),
                    multiview_mask: None,
                    cache: None,
                })
            })
            .map_err(|error| anyhow::anyhow!("{}: {fragment}: {error}", shader.label))
        });
        let pipeline = pipeline.map_err(|error| format!("{error:#}"));
        self.draws.insert(key, pipeline.clone());
        pipeline.map_err(anyhow::Error::msg)
    }
}

/// Creates a GPU object and returns why it is invalid, so that a bad shader only loses its effect. Browsers report
/// errors later, so there they go to the device's error handler.
fn checked<T>(device: &wgpu::Device, create: impl FnOnce() -> T) -> Result<T, String> {
    #[cfg(not(target_family = "wasm"))]
    {
        let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
        let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let created = create();
        // Scopes are popped in the reverse of the order they were pushed in.
        let validation = gpui::block_on(validation.pop());
        let internal = gpui::block_on(internal.pop());
        match validation.or(internal) {
            Some(error) => Err(error.to_string()),
            None => Ok(created),
        }
    }
    #[cfg(target_family = "wasm")]
    {
        _ = device;
        Ok(create())
    }
}

fn pipeline_layout(
    device: &wgpu::Device,
    entries: &[wgpu::BindGroupLayoutEntry],
) -> wgpu::PipelineLayout {
    let bindings = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("effect_bindings"),
        entries,
    });
    device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("effect_pipeline_layout"),
        bind_group_layouts: &[Some(&bindings)],
        immediate_size: 0,
    })
}

fn copy_stale_areas(
    encoder: &mut wgpu::CommandEncoder,
    frame: &wgpu::Texture,
    snapshot: &wgpu::Texture,
    runs: &mut [Run<'_>],
) {
    let needs_copy = |run: &Run<'_>| {
        run.stale.is_some()
            && run.placed.effect.steps[run.next..]
                .iter()
                .take_while(|step| step.target() != EffectTarget::Frame || step.reads_frame())
                .any(EffectStep::reads_frame)
    };
    for run in runs {
        if !needs_copy(run) {
            continue;
        }
        let Some(area) = run.stale.take() else {
            continue;
        };
        let Some([x, y, width, height]) = effect_scissor(area, None, frame.width(), frame.height())
        else {
            continue;
        };
        let at = |texture| wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d { x, y, z: 0 },
            aspect: wgpu::TextureAspect::All,
        };
        encoder.copy_texture_to_texture(
            at(frame),
            at(snapshot),
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
    }
}

fn effect_render_pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    load: wgpu::LoadOp<wgpu::Color>,
) -> wgpu::RenderPass<'a> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("effect_pass"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view,
            resolve_target: None,
            ops: wgpu::Operations {
                load,
                store: wgpu::StoreOp::Store,
            },
            depth_slice: None,
        })],
        ..Default::default()
    })
}

fn mip_view(texture: &wgpu::Texture, mip: u32) -> wgpu::TextureView {
    texture.create_view(&wgpu::TextureViewDescriptor {
        base_mip_level: mip,
        mip_level_count: Some(1),
        ..Default::default()
    })
}

fn texture_bytes(texture: EffectTexture) -> u64 {
    (0..texture.mip_levels)
        .map(|mip| {
            let [width, height] = texture.size.map(|side| u64::from((side >> mip).max(1)));
            width * height * u64::from(texture.format.bytes_per_texel())
        })
        .sum()
}

fn texture_format(format: EffectFormat) -> wgpu::TextureFormat {
    match format {
        EffectFormat::Rgba8Unorm => wgpu::TextureFormat::Rgba8Unorm,
        EffectFormat::Rgba16Float => wgpu::TextureFormat::Rgba16Float,
        EffectFormat::R32Float => wgpu::TextureFormat::R32Float,
        EffectFormat::R8Unorm => wgpu::TextureFormat::R8Unorm,
    }
}

fn check_texture(device: &wgpu::Device, description: &EffectTexture) -> Result<()> {
    let limit = device.limits().max_texture_dimension_2d;
    let [width, height] = description.size;
    anyhow::ensure!(
        (1..=limit).contains(&width)
            && (1..=limit).contains(&height)
            && (1..=width.max(height).ilog2() + 1).contains(&description.mip_levels),
        "invalid effect texture size {width}x{height} with {} mip levels",
        description.mip_levels
    );
    Ok(())
}

fn new_texture(
    device: &wgpu::Device,
    description: &EffectTexture,
    usage: wgpu::TextureUsages,
) -> wgpu::Texture {
    let [width, height] = description.size;
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("effect_texture"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: description.mip_levels,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: texture_format(description.format),
        usage,
        view_formats: &[],
        texture_binding_view_dimension: None,
    })
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;
    use gpui::{BackdropEffect, ContentMask, PlatformHeadlessRenderer as _, Scene, test_effects};
    use std::rc::Rc;

    const SIZE: [u32; 2] = [64, 64];
    const RED: [u8; 4] = [0, 0, 255, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const BLUE: [u8; 4] = [255, 0, 0, 255];
    const CYAN: [u8; 4] = [255, 255, 0, 255];

    fn size() -> Size<DevicePixels> {
        gpui::size(DevicePixels(64), DevicePixels(64))
    }

    fn quad(x: f32, y: f32, width: f32, height: f32, color: gpui::Hsla) -> gpui::Quad {
        let bounds = Bounds {
            origin: gpui::point(ScaledPixels(x), ScaledPixels(y)),
            size: gpui::size(ScaledPixels(width), ScaledPixels(height)),
        };
        gpui::Quad {
            bounds,
            content_mask: ContentMask { bounds },
            background: color.into(),
            ..Default::default()
        }
    }

    fn paint(scene: &mut Scene, effect: BackdropEffect, clip_width: f32) {
        let clip = ContentMask {
            bounds: quad(0., 0., clip_width, 64., gpui::red()).bounds,
        };
        scene.insert_primitive(gpui::PaintCustom::backdrop_effect(Rc::new(effect), clip));
    }

    fn pixel(image: &gpui::BgraImage, x: usize, y: usize) -> [u8; 4] {
        image.pixels()[y * 64 + x]
    }

    fn scene(color: gpui::Hsla, clip_width: f32) -> Scene {
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0., 0., 64., 64., color));
        paint(
            &mut scene,
            test_effects::inversion([8., 8., 48., 48.], SIZE),
            clip_width,
        );
        scene.insert_primitive(quad(24., 24., 16., 16., gpui::rgb(0x00ff00).into()));
        scene.finish();
        scene
    }

    #[test]
    fn effects_keep_the_drawing_order_and_their_clip() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let image = renderer.render_scene_to_image(&scene(gpui::red(), 48.), size())?;
        assert_eq!(pixel(&image, 2, 2), RED);
        assert_eq!(pixel(&image, 12, 12), CYAN);
        assert_eq!(pixel(&image, 32, 32), GREEN);
        assert_eq!(pixel(&image, 47, 12), CYAN);
        assert_eq!(pixel(&image, 48, 12), RED);
        Ok(())
    }

    #[test]
    fn compute_steps_and_images_draw() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let image = test_effects::green_image();
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0., 0., 64., 64., gpui::red()));
        paint(
            &mut scene,
            test_effects::channel_rotation([0., 0., 32., 64.], SIZE),
            64.,
        );
        paint(
            &mut scene,
            test_effects::image_over(image, [32., 0., 32., 64.], SIZE),
            64.,
        );
        scene.finish();
        for _ in 0..2 {
            let rendered = renderer.render_scene_to_image(&scene, size())?;
            assert_eq!(pixel(&rendered, 16, 32), BLUE);
            assert_eq!(pixel(&rendered, 48, 32), GREEN);
        }
        Ok(())
    }

    #[test]
    fn an_effect_image_that_failed_to_allocate_is_drawn_later() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::with_own_device()?;
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0., 0., 64., 64., gpui::red()));
        paint(
            &mut scene,
            test_effects::image_over(test_effects::green_image(), [32., 0., 32., 64.], SIZE),
            64.,
        );
        scene.finish();
        renderer.render_scene_to_image(&scene, size())?;

        // wgpu returns a texture like this one when it runs out of memory, too.
        let description = EffectTexture {
            size: SIZE,
            format: EffectFormat::Rgba8Unorm,
            mip_levels: 1,
        };
        let failed = new_texture(
            &renderer.context.device,
            &description,
            wgpu::TextureUsages::empty(),
        );
        assert!(renderer.check_gpu_errors().is_err());
        renderer.render_scene_to_image(&scene, size())?;
        for image in renderer.core.effects.images.values_mut() {
            image.texture = failed.clone();
        }

        assert!(renderer.render_scene_to_image(&scene, size()).is_err());
        let rendered = renderer.render_scene_to_image(&scene, size())?;
        assert_eq!(pixel(&rendered, 48, 32), GREEN);
        Ok(())
    }

    #[test]
    fn only_effects_that_read_the_frame_keep_a_snapshot() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let mut image_only = Scene::default();
        paint(
            &mut image_only,
            test_effects::image_over(test_effects::green_image(), [0., 0., 64., 64.], SIZE),
            64.,
        );
        image_only.finish();

        let mut mixed = Scene::default();
        paint(
            &mut mixed,
            test_effects::image_over(test_effects::green_image(), [0., 0., 64., 64.], SIZE),
            64.,
        );
        paint(
            &mut mixed,
            test_effects::inversion([0., 0., 32., 64.], SIZE),
            64.,
        );
        mixed.finish();

        let magenta = [255, 0, 255, 255];
        for (scene, reads_frame, left) in [
            (&image_only, false, GREEN),
            (&mixed, true, magenta),
            (&image_only, false, GREEN),
        ] {
            let image = renderer.render_scene_to_image(scene, size())?;
            assert_eq!(renderer.core.effects.snapshot.is_some(), reads_frame);
            assert_eq!(pixel(&image, 48, 32), GREEN);
            assert_eq!(pixel(&image, 16, 32), left);
        }
        Ok(())
    }

    #[test]
    fn a_damaged_frame_with_an_effect_is_drawn_in_full() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        renderer.render_scene(&scene(gpui::red(), 64.), size())?;
        let damage = Bounds {
            origin: gpui::point(DevicePixels(0), DevicePixels(0)),
            size: gpui::size(DevicePixels(12), DevicePixels(12)),
        };
        renderer.render_scene_damaged(&scene(gpui::blue(), 64.), size(), Some(damage))?;
        let damaged = renderer.read_image()?;
        let full = renderer.render_scene_to_image(&scene(gpui::blue(), 64.), size())?;
        assert!(damaged == full);
        Ok(())
    }

    #[test]
    fn support_is_reported_as_effects_are_drawn() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        assert!(renderer.supports_backdrop_effects());
        assert!(
            !renderer
                .core
                .effects
                .supports(wgpu::TextureUsages::RENDER_ATTACHMENT),
            "a frame that can't be copied from"
        );
        // As on a GPU without compute shaders.
        renderer.core.effects.supported = false;
        assert!(!renderer.supports_backdrop_effects());
        let image = renderer.render_scene_to_image(&scene(gpui::red(), 64.), size())?;
        assert_eq!(pixel(&image, 12, 12), RED);
        Ok(())
    }

    #[test]
    fn texture_bytes_accounts_for_format_and_mips() {
        assert_eq!(
            texture_bytes(EffectTexture {
                size: [64, 64],
                format: EffectFormat::Rgba8Unorm,
                mip_levels: 3,
            }),
            (64 * 64 + 32 * 32 + 16 * 16) * 4
        );
        assert_eq!(
            texture_bytes(EffectTexture {
                size: [16, 8],
                format: EffectFormat::Rgba16Float,
                mip_levels: 1,
            }),
            16 * 8 * 8
        );
        assert_eq!(
            texture_bytes(EffectTexture {
                size: [4, 2],
                format: EffectFormat::R32Float,
                mip_levels: 4,
            }),
            (4 * 2 + 2 + 1 + 1) * 4
        );
        assert_eq!(
            texture_bytes(EffectTexture {
                size: [16, 16],
                format: EffectFormat::R8Unorm,
                mip_levels: 1,
            }),
            16 * 16
        );
    }

    fn rotation_scene(effect_size: [u32; 2]) -> Scene {
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0., 0., 64., 64., gpui::red()));
        paint(
            &mut scene,
            test_effects::channel_rotation([0., 0., 64., 64.], effect_size),
            64.,
        );
        scene.finish();
        scene
    }

    #[test]
    fn effect_pool_evicts_oldest_idle_textures_over_budget() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let bytes_32 = 32 * 32 * 4;
        let bytes_48 = 48 * 48 * 4;
        let bytes_64 = 64 * 64 * 4;
        let budget = bytes_48 + bytes_64;
        assert!(bytes_32 + bytes_48 <= budget);
        assert!(bytes_32 + bytes_48 + bytes_64 > budget);
        renderer.core.effects.pool_bytes_limit = budget;

        renderer.render_scene(&rotation_scene([32, 32]), size())?;
        renderer.render_scene(&rotation_scene([48, 48]), size())?;
        assert_eq!(renderer.core.effects.pool.len(), 2);

        renderer.render_scene(&rotation_scene([64, 64]), size())?;
        let sizes: Vec<[u32; 2]> = renderer
            .core
            .effects
            .pool
            .iter()
            .map(|pooled| pooled.description.size)
            .collect();
        let pooled_bytes: u64 = renderer
            .core
            .effects
            .pool
            .iter()
            .map(|pooled| texture_bytes(pooled.description))
            .sum();
        assert!(pooled_bytes <= budget);
        assert_eq!(sizes.len(), 2);
        assert!(sizes.contains(&[48, 48]));
        assert!(sizes.contains(&[64, 64]));
        assert!(!sizes.contains(&[32, 32]));

        let len_before = renderer.core.effects.pool.len();
        renderer.render_scene(&rotation_scene([64, 64]), size())?;
        assert_eq!(renderer.core.effects.pool.len(), len_before);
        Ok(())
    }

    #[test]
    fn effect_pool_returns_to_budget_on_the_first_frame_without_effects() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        renderer.core.effects.pool_bytes_limit = 64 * 64 * 4;
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0., 0., 64., 64., gpui::red()));
        for x in [0., 32.] {
            paint(
                &mut scene,
                test_effects::channel_rotation([x, 0., 32., 64.], SIZE),
                64.,
            );
        }
        scene.finish();

        renderer.render_scene(&scene, size())?;
        assert_eq!(renderer.core.effects.pool.len(), 2);
        renderer.render_scene(&Scene::default(), size())?;
        assert_eq!(renderer.core.effects.pool.len(), 1);
        let retained = renderer.core.effects.pool[0].texture.clone();

        let image = renderer.render_scene_to_image(&scene, size())?;
        let pool = &renderer.core.effects.pool;
        assert!(pool.iter().any(|pooled| pooled.texture == retained));
        assert_eq!(pixel(&image, 16, 32), BLUE);
        assert_eq!(pixel(&image, 48, 32), BLUE);
        Ok(())
    }

    #[test]
    fn effect_pool_keeps_latest_run_textures_even_above_budget() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        renderer.core.effects.pool_bytes_limit = 1;
        renderer.render_scene(&rotation_scene([64, 64]), size())?;
        assert_eq!(renderer.core.effects.pool.len(), 1);
        assert_eq!(renderer.core.effects.pool[0].description.size, [64, 64]);
        assert!(!renderer.core.effects.pool[0].in_use);

        renderer.core.effects.release_temporaries();
        assert!(renderer.core.effects.pool.is_empty());
        assert!(renderer.core.effects.snapshot.is_none());
        Ok(())
    }
}
