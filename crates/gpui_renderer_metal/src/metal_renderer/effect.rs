//! Runs [`gpui::BackdropEffect`]s: copies the frame below each effect, then runs its compute and draw steps.
//! [`MetalRenderer`] does it for the effects of a scene, and [`EffectRenderer`] for a caller's own texture.

use super::*;
use gpui::{
    BackdropEffect, EffectBinding, EffectBlend, EffectContents, EffectFormat, EffectImage,
    EffectShader, EffectStep, EffectTarget, EffectTexture, PlacedEffect, effect_scissor,
};
use naga::back::msl;
use objc2_metal::{
    MTLBlitCommandEncoder, MTLCommandBufferStatus, MTLComputeCommandEncoder,
    MTLComputePipelineState, MTLFunction, MTLFunctionType, MTLOrigin, MTLRegion, MTLResource,
    MTLSamplerAddressMode, MTLSamplerDescriptor, MTLSamplerMinMagFilter, MTLSamplerMipFilter,
    MTLSamplerState, MTLScissorRect, MTLSize, MTLTextureType,
};
use std::{
    any::Any,
    collections::HashMap,
    rc::{Rc, Weak},
};

type Texture = Retained<ProtocolObject<dyn MTLTexture>>;
type Buffer = Retained<ProtocolObject<dyn MTLBuffer>>;
type CommandBuffer = ProtocolObject<dyn MTLCommandBuffer>;
type RenderPipeline = Retained<ProtocolObject<dyn MTLRenderPipelineState>>;
type ComputePipeline = Retained<ProtocolObject<dyn MTLComputePipelineState>>;

/// The largest buffer that Metal copies into the command buffer itself.
const INLINE_BYTES: usize = 4096;
/// Threads per threadgroup of every compute entry point.
const WORKGROUP: usize = 8;
/// The largest width and height of a texture.
const MAX_SIZE: u32 = 16384;
/// Metal has this many texture and buffer slots per stage that a binding number can name.
const MAX_BINDINGS: usize = 31;
/// And this many sampler slots.
const MAX_SAMPLERS: usize = 16;
/// Temporary textures that the latest effects didn't use are dropped while all of them together take more than this.
const POOL_BYTES: u64 = 128 << 20;
/// How many frames of a scene renderer a temporary texture survives without being used.
const IDLE_FRAMES: u64 = 2;
/// How many [`EffectRenderer::encode`] calls a temporary texture survives without being used.
const IDLE_ENCODES: u64 = 64;

/// GPU objects for backdrop effects, reused across frames.
#[derive(Default)]
pub(super) struct Effects {
    modules: HashMap<*const u8, Result<Module, String>>,
    draws: HashMap<DrawKey, Result<RenderPipeline, String>>,
    computes: HashMap<(*const u8, &'static str), Result<ComputePipeline, String>>,
    sampler: Option<Retained<ProtocolObject<dyn MTLSamplerState>>>,
    /// Intermediate textures and copies of frames, shared by all effects.
    pool: Vec<PooledTexture>,
    images: HashMap<*const EffectImage, CachedImage>,
    /// Advances once per frame of a scene, or per call of [`EffectRenderer::encode`].
    frame: u64,
    /// Advances once per [`Effects::run`].
    run: u64,
    /// Everything the current run binds, for command buffers that don't retain their resources. `None` when the
    /// command buffers are known to retain them.
    used: Option<Vec<Box<dyn Any>>>,
}

type DrawKey = (
    *const u8,
    &'static str,
    &'static str,
    EffectBlend,
    MTLPixelFormat,
);

struct Module {
    library: Retained<ProtocolObject<dyn MTLLibrary>>,
    entry_points: HashMap<String, String>,
}

/// What a pooled texture has to match to be used again.
#[derive(Clone, Copy, PartialEq)]
enum PoolKey {
    /// An [`EffectTexture`].
    Intermediate(EffectTexture),
    /// A copy of a frame. Only the parts below effects are kept up to date.
    Snapshot([usize; 2], MTLPixelFormat),
}

impl PoolKey {
    fn bytes(&self) -> u64 {
        match *self {
            Self::Intermediate(texture) => (0..texture.mip_levels)
                .map(|mip| {
                    let [width, height] = texture.size.map(|side| u64::from((side >> mip).max(1)));
                    width * height * u64::from(texture.format.bytes_per_texel())
                })
                .sum(),
            Self::Snapshot([width, height], format) => {
                let texel = if format == MTLPixelFormat::RGBA16Float {
                    8
                } else {
                    4
                };
                width as u64 * height as u64 * texel
            }
        }
    }
}

struct PooledTexture {
    key: PoolKey,
    texture: Texture,
    in_use: bool,
    last_frame: u64,
    last_run: u64,
}

struct CachedImage {
    owner: Weak<EffectImage>,
    texture: Texture,
    /// The command buffer that writes the image, until it is known to have completed.
    written_by: Option<Retained<CommandBuffer>>,
}

impl CachedImage {
    /// Whether work encoded into `command_buffer` can read the image.
    fn readable_in(&self, command_buffer: &CommandBuffer) -> bool {
        self.written_by.as_deref().is_none_or(|writer| {
            std::ptr::eq(writer, command_buffer)
                || matches!(
                    writer.status(),
                    MTLCommandBufferStatus::Committed
                        | MTLCommandBufferStatus::Scheduled
                        | MTLCommandBufferStatus::Completed
                )
        })
    }
}

/// An effect to run and where it may draw.
#[derive(Clone, Copy)]
pub(super) struct Job<'a> {
    effect: &'a BackdropEffect,
    clip: ContentMask<ScaledPixels>,
}

impl<'a> Job<'a> {
    pub(super) fn placed(placed: &'a PlacedEffect) -> Self {
        Self {
            effect: &placed.effect,
            clip: placed.clip,
        }
    }
}

/// The state of one effect while a group of effects runs.
struct Run<'a> {
    job: Job<'a>,
    textures: Vec<Texture>,
    next: usize,
    /// The part of the frame that changed since it was last copied to the snapshot.
    stale: Option<Bounds<ScaledPixels>>,
}

impl Run<'_> {
    fn step(&self) -> Option<&EffectStep> {
        self.job.effect.steps.get(self.next)
    }
}

/// Splits items that follow each other into groups in which none reads what an earlier one draws.
pub(super) fn groups<T>(items: &[T], reads: impl Fn(&T, &T) -> bool) -> impl Iterator<Item = &[T]> {
    groups_by(items, move |item, earlier| {
        earlier.iter().any(|other| reads(item, other))
    })
}

fn kept_conflicts(steps: &[EffectStep]) -> impl Fn(&[EffectStep]) -> bool + '_ {
    fn accesses(steps: &[EffectStep]) -> impl Iterator<Item = &Rc<EffectImage>> {
        steps
            .iter()
            .flat_map(EffectStep::bindings)
            .filter_map(|binding| match binding {
                EffectBinding::Image(image) if matches!(image.contents, EffectContents::Kept) => {
                    Some(image)
                }
                _ => None,
            })
    }

    let images: Vec<_> = accesses(steps).collect();
    let writes: Vec<_> = steps.iter().filter_map(EffectStep::kept_image).collect();
    move |other| {
        (!images.is_empty()
            && other
                .iter()
                .filter_map(EffectStep::kept_image)
                .any(|write| images.iter().any(|image| Rc::ptr_eq(image, write))))
            || (!writes.is_empty()
                && accesses(other).any(|image| writes.iter().any(|write| Rc::ptr_eq(write, image))))
    }
}

/// Разбивает последовательность на группы без пересечения областей и конфликтов доступа к Kept.
fn job_groups<'a, 'effect>(jobs: &'a [Job<'effect>]) -> impl Iterator<Item = &'a [Job<'effect>]> {
    groups_by(jobs, |job, earlier| {
        let effect = job.effect;
        let kept_conflicts = kept_conflicts(&effect.steps);
        earlier.iter().any(|other| {
            effect.bounds.intersects(&other.effect.bounds) || kept_conflicts(&other.effect.steps)
        })
    })
}

fn groups_by<T>(items: &[T], conflicts: impl Fn(&T, &[T]) -> bool) -> impl Iterator<Item = &[T]> {
    let mut rest = items;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let len = (1..rest.len())
            .find(|&index| conflicts(&rest[index], &rest[..index]))
            .unwrap_or(rest.len());
        let (group, tail) = rest.split_at(len);
        rest = tail;
        Some(group)
    })
}

/// Draws [`BackdropEffect`]s over textures of the caller's own, in the caller's command buffers.
///
/// Keep one for as long as effects are drawn: it holds the compiled shaders, the [`EffectImage`]s that are still
/// alive and the intermediate textures.
///
/// # Example
///
/// ```ignore
/// let mut effects = EffectRenderer::new(&device);
/// // Draw the content that is below the effect into `frame` and end that encoder.
/// effects.encode(&effect, &frame, &command_buffer)?;
/// // Encode what belongs above the effect, then commit.
/// command_buffer.commit();
/// ```
pub struct EffectRenderer {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    effects: Effects,
}

impl EffectRenderer {
    /// Creates a renderer. Everything is allocated on the first [`Self::encode`].
    pub fn new(device: &ProtocolObject<dyn MTLDevice>) -> Self {
        Self {
            device: device.retain(),
            effects: Effects {
                used: Some(Vec::new()),
                ..Default::default()
            },
        }
    }

    /// Encodes `effect` into `command_buffer`, reading and drawing over `frame`. The effect is clipped only to its
    /// own bounds, which are in the pixels of `frame`. The result is the same as that of the effect in a scene.
    ///
    /// `frame` is a 2D texture with render target usage that isn't framebuffer-only, in `BGRA8Unorm`,
    /// `BGRA8Unorm_sRGB`, `RGBA8Unorm` or `RGBA16Float`. Private and shared storage both work. It is retained by
    /// the command buffer's completion handler, as is everything else the effect binds.
    ///
    /// The command buffer must not have an open encoder or have been committed. This function neither commits it
    /// nor waits. Command buffers that use one renderer have to be committed to one queue in the order they were
    /// encoded. The renderer works on the device of `frame`, and drops what it cached if that device changes.
    ///
    /// Shaders are trusted: a shader that reads past the end of a binding it declared is not caught.
    ///
    /// # Errors
    ///
    /// Returns an error for a `frame` or command buffer that doesn't meet the above, for an effect that names
    /// missing textures, mip levels or entry points, and for shaders that don't compile. An error found after
    /// encoding started leaves the command buffer usable, with part of the effect encoded.
    pub fn encode(
        &mut self,
        effect: &BackdropEffect,
        frame: &ProtocolObject<dyn MTLTexture>,
        command_buffer: &ProtocolObject<dyn MTLCommandBuffer>,
    ) -> Result<()> {
        objc2::rc::autoreleasepool(|_| self.encode_in_pool(effect, frame, command_buffer))
    }

    fn encode_in_pool(
        &mut self,
        effect: &BackdropEffect,
        frame: &ProtocolObject<dyn MTLTexture>,
        command_buffer: &CommandBuffer,
    ) -> Result<()> {
        let device = frame.device();
        anyhow::ensure!(
            std::ptr::eq(&*device, &*command_buffer.device()),
            "the frame and the command buffer belong to different devices"
        );
        anyhow::ensure!(
            matches!(
                command_buffer.status(),
                MTLCommandBufferStatus::NotEnqueued | MTLCommandBufferStatus::Enqueued
            ),
            "the command buffer was already committed"
        );
        anyhow::ensure!(
            frame.textureType() == MTLTextureType::Type2D && frame.sampleCount() == 1,
            "the frame must be a 2D texture without multisampling"
        );
        anyhow::ensure!(!frame.isFramebufferOnly(), "the frame is framebuffer-only");
        let usage = frame.usage();
        anyhow::ensure!(
            usage == MTLTextureUsage::Unknown || usage.contains(MTLTextureUsage::RenderTarget),
            "the frame lacks render target usage"
        );
        let format = frame.pixelFormat();
        anyhow::ensure!(
            matches!(
                format,
                MTLPixelFormat::BGRA8Unorm
                    | MTLPixelFormat::BGRA8Unorm_sRGB
                    | MTLPixelFormat::RGBA8Unorm
                    | MTLPixelFormat::RGBA16Float
            ),
            "unsupported frame format {format:?}"
        );
        if !std::ptr::eq(&*device, &*self.device) {
            self.device = device;
            self.effects = Effects {
                used: Some(Vec::new()),
                ..Default::default()
            };
        }

        let job = Job {
            effect,
            clip: ContentMask {
                bounds: effect.bounds,
            },
        };
        self.effects.begin_frame_keeping(IDLE_ENCODES);
        // Fail before anything is encoded if the effect can't run.
        let result = self
            .effects
            .prepare(
                &self.device,
                command_buffer,
                frame,
                &effect.textures,
                &effect.steps,
            )
            .and_then(|()| {
                self.effects
                    .run_checked(&self.device, command_buffer, frame, &[job])
            });

        // Also after an error: the caller may still commit what was encoded.
        let mut used = self.effects.used.replace(Vec::new()).unwrap_or_default();
        if !used.is_empty() {
            used.push(Box::new(frame.retain()));
            let used = std::cell::Cell::new(Some(used));
            let block = RcBlock::new(move |_: ptr::NonNull<CommandBuffer>| {
                drop(used.take());
            });
            // SAFETY: Metal copies the block and calls it once, after the command buffer completes. The block only
            // drops references.
            unsafe {
                command_buffer.addCompletedHandler(RcBlock::as_ptr(&block));
            }
        }
        result
    }

    /// The number and total size in bytes of the intermediate textures kept for later calls.
    #[cfg(test)]
    pub(super) fn pooled(&self) -> (usize, u64) {
        let pool = &self.effects.pool;
        (
            pool.len(),
            pool.iter().map(|pooled| pooled.key.bytes()).sum(),
        )
    }
}

impl Effects {
    /// Starts a frame of a scene, dropping temporary textures that the last frames didn't use.
    pub(super) fn begin_frame(&mut self) {
        self.begin_frame_keeping(IDLE_FRAMES);
    }

    fn begin_frame_keeping(&mut self, idle: u64) {
        self.frame += 1;
        let frame = self.frame;
        self.pool.retain(|pooled| frame - pooled.last_frame <= idle);
        self.release_dead_images();
    }

    fn release_dead_images(&mut self) {
        self.images.retain(|_, image| {
            if image
                .written_by
                .as_ref()
                .is_some_and(|writer| writer.status() == MTLCommandBufferStatus::Completed)
            {
                image.written_by = None;
            }
            image.owner.strong_count() > 0
        });
    }

    fn keep<T: Clone + 'static>(&mut self, object: &T) {
        if let Some(used) = &mut self.used {
            used.push(Box::new(object.clone()));
        }
    }

    /// Runs effects in order. An effect that can't be prepared is logged and left out.
    pub(super) fn run(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        frame: &ProtocolObject<dyn MTLTexture>,
        jobs: &[Job<'_>],
    ) -> Result<()> {
        if frame.isFramebufferOnly() {
            log::error!("the frame can't be read, so backdrop effects are not drawn");
            return Ok(());
        }
        let mut ready = Vec::with_capacity(jobs.len());
        for job in jobs {
            let effect = job.effect;
            match self.prepare(
                device,
                command_buffer,
                frame,
                &effect.textures,
                &effect.steps,
            ) {
                Ok(()) => ready.push(*job),
                Err(error) => log::error!("skipping a backdrop effect: {error:#}"),
            }
        }
        self.run_checked(device, command_buffer, frame, &ready)
    }

    /// Runs effects that [`Self::prepare`] accepted.
    fn run_checked(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        frame: &ProtocolObject<dyn MTLTexture>,
        jobs: &[Job<'_>],
    ) -> Result<()> {
        self.run += 1;
        self.release_dead_images();
        let mut result = Ok(());
        for group in job_groups(jobs) {
            result = self.run_group(device, command_buffer, frame, group);
            // Metal keeps the order of accesses to a texture, so the next group can use them again.
            for pooled in &mut self.pool {
                pooled.in_use = false;
            }
            if result.is_err() {
                break;
            }
        }
        self.trim();
        result
    }

    /// Drops the textures unused for longest, down to [`POOL_BYTES`], keeping those of the latest run.
    fn trim(&mut self) {
        let mut bytes: u64 = self.pool.iter().map(|pooled| pooled.key.bytes()).sum();
        while bytes > POOL_BYTES {
            let oldest = self
                .pool
                .iter()
                .enumerate()
                .filter(|(_, pooled)| pooled.last_run != self.run)
                .min_by_key(|(_, pooled)| pooled.last_run);
            let Some((index, _)) = oldest else {
                break;
            };
            bytes -= self.pool.swap_remove(index).key.bytes();
        }
    }

    /// Runs effects that don't overlap. Steps of the same kind share an encoder.
    fn run_group(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        frame: &ProtocolObject<dyn MTLTexture>,
        group: &[Job<'_>],
    ) -> Result<()> {
        let snapshot = group
            .iter()
            .any(|job| job.effect.steps.iter().any(EffectStep::reads_frame))
            .then(|| {
                let size = [frame.width(), frame.height()];
                let format = frame.pixelFormat();
                self.acquire(PoolKey::Snapshot(size, format), || {
                    new_texture(
                        device,
                        size,
                        1,
                        format,
                        MTLTextureUsage::ShaderRead,
                        MTLStorageMode::Private,
                    )
                })
            })
            .transpose()?;
        let mut runs = Vec::with_capacity(group.len());
        for job in group {
            runs.push(Run {
                job: *job,
                textures: self.allocate(device, &job.effect.textures)?,
                next: 0,
                stale: Some(job.effect.bounds),
            });
        }
        while runs.iter().any(|run| run.step().is_some()) {
            if let Some(snapshot) = &snapshot {
                copy_stale_areas(command_buffer, frame, snapshot, &mut runs)?;
            }
            self.run_computes(device, command_buffer, snapshot.as_ref(), &mut runs)?;
            self.run_offscreen_draws(device, command_buffer, snapshot.as_ref(), &mut runs)?;
            self.run_frame_draws(device, command_buffer, frame, snapshot.as_ref(), &mut runs)?;
        }
        Ok(())
    }

    fn acquire(
        &mut self,
        key: PoolKey,
        create: impl FnOnce() -> Result<Texture>,
    ) -> Result<Texture> {
        let free = self
            .pool
            .iter()
            .position(|pooled| !pooled.in_use && pooled.key == key);
        let index = match free {
            Some(index) => index,
            None => {
                self.pool.push(PooledTexture {
                    key,
                    texture: create()?,
                    in_use: false,
                    last_frame: 0,
                    last_run: 0,
                });
                self.pool.len() - 1
            }
        };
        let pooled = &mut self.pool[index];
        pooled.in_use = true;
        pooled.last_frame = self.frame;
        pooled.last_run = self.run;
        let texture = pooled.texture.clone();
        self.keep(&texture);
        Ok(texture)
    }

    fn allocate(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        descriptions: &[EffectTexture],
    ) -> Result<Vec<Texture>> {
        descriptions
            .iter()
            .map(|description| {
                self.acquire(PoolKey::Intermediate(*description), || {
                    new_effect_texture(device, description)
                })
            })
            .collect()
    }

    /// Builds the pipelines and images that `steps` need.
    fn prepare(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        frame: &ProtocolObject<dyn MTLTexture>,
        textures: &[EffectTexture],
        steps: &[EffectStep],
    ) -> Result<()> {
        self.prepare_steps(device, command_buffer, frame, textures, steps, None)
    }

    /// [`Self::prepare`], for the steps of an effect or of an [`EffectImage`].
    fn prepare_steps(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        frame: &ProtocolObject<dyn MTLTexture>,
        textures: &[EffectTexture],
        steps: &[EffectStep],
        image_format: Option<EffectFormat>,
    ) -> Result<()> {
        validate(textures, steps, image_format)?;
        if self.sampler.is_none() {
            let descriptor = MTLSamplerDescriptor::new();
            descriptor.setMinFilter(MTLSamplerMinMagFilter::Linear);
            descriptor.setMagFilter(MTLSamplerMinMagFilter::Linear);
            descriptor.setMipFilter(MTLSamplerMipFilter::Linear);
            descriptor.setSAddressMode(MTLSamplerAddressMode::ClampToEdge);
            descriptor.setTAddressMode(MTLSamplerAddressMode::ClampToEdge);
            self.sampler = device.newSamplerStateWithDescriptor(&descriptor);
        }
        for step in steps {
            match step {
                EffectStep::Compute { shader, entry, .. } => {
                    self.compute_pipeline(device, shader, entry)?;
                }
                EffectStep::Draw {
                    shader,
                    vertex,
                    fragment,
                    blend,
                    target,
                    ..
                } => {
                    // Image pipelines are built when the image is written.
                    let format = match target {
                        EffectTarget::Frame => Some(frame.pixelFormat()),
                        EffectTarget::Texture { index, .. } => textures
                            .get(*index)
                            .map(|texture| pixel_format(texture.format)),
                        EffectTarget::Kept => step
                            .kept_image()
                            .map(|image| pixel_format(image.texture.format)),
                        EffectTarget::Image => None,
                    };
                    if let Some(format) = format {
                        self.draw_pipeline(device, shader, vertex, fragment, *blend, format)?;
                    }
                }
            }
            for binding in step.bindings() {
                if let EffectBinding::Image(image) = binding {
                    self.prepare_image(device, command_buffer, frame, image)?;
                }
            }
        }
        Ok(())
    }

    fn prepare_image(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        frame: &ProtocolObject<dyn MTLTexture>,
        image: &Rc<EffectImage>,
    ) -> Result<()> {
        let key = Rc::as_ptr(image);
        if self
            .images
            .get(&key)
            .is_some_and(|cached| cached.readable_in(command_buffer))
        {
            return Ok(());
        }
        let description = &image.texture;
        validate_texture(description)?;
        let written_by =
            matches!(image.contents, EffectContents::Steps { .. }).then(|| command_buffer.retain());
        let texture = match &image.contents {
            EffectContents::Pixels(pixels) => {
                let [width, height] = description.size;
                let bytes_per_row = width as usize * description.format.bytes_per_texel() as usize;
                anyhow::ensure!(
                    width > 0 && pixels.len() == bytes_per_row * height as usize,
                    "an effect image has {} bytes, but its size is {width}x{height}",
                    pixels.len()
                );
                let storage = if device.supportsFamily(MTLGPUFamily::Apple1) {
                    MTLStorageMode::Shared
                } else {
                    MTLStorageMode::Managed
                };
                let texture = new_texture(
                    device,
                    [width as usize, height as usize],
                    1,
                    pixel_format(description.format),
                    MTLTextureUsage::ShaderRead,
                    storage,
                )?;
                let region = MTLRegion {
                    origin: MTLOrigin { x: 0, y: 0, z: 0 },
                    size: MTLSize {
                        width: width as usize,
                        height: height as usize,
                        depth: 1,
                    },
                };
                // SAFETY: The length of `pixels` was checked against the region and the row length.
                unsafe {
                    texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                        region,
                        0,
                        ptr::NonNull::from(pixels.as_slice()).cast(),
                        bytes_per_row,
                    );
                }
                texture
            }
            EffectContents::Kept => {
                anyhow::ensure!(
                    description.mip_levels == 1,
                    "a kept image has one mip level"
                );
                new_effect_texture(device, description)?
            }
            EffectContents::Steps { textures, steps } => {
                anyhow::ensure!(
                    steps.iter().all(|step| !step.reads_frame()
                        && !matches!(step.target(), EffectTarget::Frame | EffectTarget::Kept)),
                    "an effect image can't use the frame"
                );
                anyhow::ensure!(
                    steps.iter().all(|step| !matches!(
                        step.target(),
                        EffectTarget::Image if description.mip_levels != 1
                    )),
                    "steps can only write an effect image with one mip level"
                );
                self.prepare_steps(
                    device,
                    command_buffer,
                    frame,
                    textures,
                    steps,
                    Some(description.format),
                )?;
                let texture = new_effect_texture(device, description)?;
                // Textures that the effect being prepared already holds stay taken.
                let taken: Vec<_> = self.pool.iter().map(|pooled| pooled.in_use).collect();
                let textures = self.allocate(device, textures)?;
                let result = steps.iter().try_for_each(|step| {
                    self.run_image_step(device, command_buffer, step, &textures, &texture)
                });
                for (index, pooled) in self.pool.iter_mut().enumerate() {
                    pooled.in_use = taken.get(index).copied().unwrap_or(false);
                }
                result?;
                texture
            }
        };
        self.images.insert(
            key,
            CachedImage {
                owner: Rc::downgrade(image),
                texture,
                written_by,
            },
        );
        Ok(())
    }

    fn run_image_step(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        step: &EffectStep,
        textures: &[Texture],
        image: &Texture,
    ) -> Result<()> {
        match step {
            EffectStep::Compute { .. } => {
                let encoder = command_buffer
                    .computeCommandEncoder()
                    .context("creating compute encoder")?;
                let result =
                    self.encode_compute(device, &encoder, step, None, textures, Some(image));
                encoder.endEncoding();
                result
            }
            EffectStep::Draw { .. } => {
                self.draw_offscreen(device, command_buffer, step, None, textures, Some(image))
            }
        }
    }

    fn run_computes(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        snapshot: Option<&Texture>,
        runs: &mut [Run<'_>],
    ) -> Result<()> {
        let is_ready = |run: &Run<'_>| {
            run.step().is_some_and(|step| {
                matches!(step, EffectStep::Compute { .. })
                    && !(step.reads_frame() && run.stale.is_some())
            })
        };
        if !runs.iter().any(is_ready) {
            return Ok(());
        }
        let encoder = command_buffer
            .computeCommandEncoder()
            .context("creating compute encoder")?;
        let mut result = Ok(());
        'runs: for run in runs {
            while is_ready(run) {
                let Some(step) = run.step() else { break };
                result = self.encode_compute(device, &encoder, step, snapshot, &run.textures, None);
                if result.is_err() {
                    break 'runs;
                }
                run.next += 1;
            }
        }
        encoder.endEncoding();
        result
    }

    fn encode_compute(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        encoder: &ProtocolObject<dyn MTLComputeCommandEncoder>,
        step: &EffectStep,
        snapshot: Option<&Texture>,
        textures: &[Texture],
        image: Option<&Texture>,
    ) -> Result<()> {
        let EffectStep::Compute {
            shader,
            entry,
            bindings,
            target,
            workgroups,
        } = step
        else {
            anyhow::bail!("not a compute step");
        };
        let pipeline = self.compute_pipeline(device, shader, entry)?;
        self.keep(&pipeline);
        encoder.setComputePipelineState(&pipeline);
        for (slot, binding) in bindings.iter().enumerate() {
            match self.resolve(device, binding, *target, snapshot, textures, image)? {
                // SAFETY: Naga assigned each resource the slot of its binding number, and the shader's author
                // declares the types that the step's bindings document.
                Resource::Texture(texture) => unsafe {
                    encoder.setTexture_atIndex(Some(&texture), slot)
                },
                Resource::Sampler(sampler) => unsafe {
                    encoder.setSamplerState_atIndex(Some(&sampler), slot)
                },
                Resource::Bytes(values) => unsafe {
                    encoder.setBytes_length_atIndex(
                        ptr::NonNull::from(values).cast(),
                        mem::size_of_val(values),
                        slot,
                    )
                },
                Resource::Buffer(buffer) => unsafe {
                    encoder.setBuffer_offset_atIndex(Some(&buffer), 0, slot)
                },
            }
        }
        encoder.dispatchThreadgroups_threadsPerThreadgroup(
            MTLSize {
                width: workgroups[0] as usize,
                height: workgroups[1] as usize,
                depth: 1,
            },
            MTLSize {
                width: WORKGROUP,
                height: WORKGROUP,
                depth: 1,
            },
        );
        Ok(())
    }

    fn run_offscreen_draws(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        snapshot: Option<&Texture>,
        runs: &mut [Run<'_>],
    ) -> Result<()> {
        for run in runs {
            while let Some(step) = run.step()
                && matches!(step, EffectStep::Draw { .. })
                && step.target() != EffectTarget::Frame
                && !(step.reads_frame() && run.stale.is_some())
            {
                self.draw_offscreen(device, command_buffer, step, snapshot, &run.textures, None)?;
                run.next += 1;
            }
        }
        Ok(())
    }

    fn draw_offscreen(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        step: &EffectStep,
        snapshot: Option<&Texture>,
        textures: &[Texture],
        image: Option<&Texture>,
    ) -> Result<()> {
        let EffectStep::Draw { target, area, .. } = step else {
            anyhow::bail!("not a draw");
        };
        let kept = step
            .kept_image()
            .and_then(|image| self.images.get(&Rc::as_ptr(image)))
            .map(|image| image.texture.clone());
        let (texture, mip) = match target {
            EffectTarget::Texture { index, mip } => (
                textures.get(*index).context("no such effect texture")?,
                *mip,
            ),
            EffectTarget::Kept => (kept.as_ref().context("no kept image to draw to")?, 0),
            EffectTarget::Image => (image.context("no image to draw to")?, 0),
            EffectTarget::Frame => anyhow::bail!("not an offscreen draw"),
        };
        let encoder = effect_render_encoder(command_buffer, texture, mip, area.is_none())?;
        let size = [
            (texture.width() >> mip).max(1) as u32,
            (texture.height() >> mip).max(1) as u32,
        ];
        let scissor = match area {
            Some(area) => effect_scissor(*area, None, size[0], size[1]),
            None => Some([0, 0, size[0], size[1]]),
        };
        let result = match scissor {
            Some(scissor) => self.encode_draw(
                device,
                &encoder,
                step,
                texture.pixelFormat(),
                scissor,
                snapshot,
                textures,
                Some(texture),
            ),
            None => Ok(()),
        };
        encoder.endEncoding();
        result
    }

    fn run_frame_draws(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        frame: &ProtocolObject<dyn MTLTexture>,
        snapshot: Option<&Texture>,
        runs: &mut [Run<'_>],
    ) -> Result<()> {
        let is_ready = |run: &Run<'_>| {
            run.step().is_some_and(|step| {
                step.target() == EffectTarget::Frame && !(step.reads_frame() && run.stale.is_some())
            })
        };
        if !runs.iter().any(is_ready) {
            return Ok(());
        }
        let encoder = effect_render_encoder(command_buffer, frame, 0, false)?;
        let mut result = Ok(());
        'runs: for run in runs {
            while is_ready(run) {
                let Some(step) = run.step() else { break };
                let EffectStep::Draw {
                    area: Some(area), ..
                } = step
                else {
                    result = Err(anyhow::anyhow!(
                        "only draws with an area can target the frame"
                    ));
                    break 'runs;
                };
                let area = *area;
                let scissor = effect_scissor(
                    area,
                    Some(&run.job.clip),
                    frame.width() as u32,
                    frame.height() as u32,
                );
                if let Some(scissor) = scissor {
                    result = self.encode_draw(
                        device,
                        &encoder,
                        step,
                        frame.pixelFormat(),
                        scissor,
                        snapshot,
                        &run.textures,
                        None,
                    );
                    if result.is_err() {
                        break 'runs;
                    }
                    run.stale = Some(run.stale.map_or(area, |stale| stale.union(&area)));
                }
                run.next += 1;
            }
        }
        encoder.endEncoding();
        result
    }

    #[expect(clippy::too_many_arguments)]
    fn encode_draw(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
        step: &EffectStep,
        format: MTLPixelFormat,
        [x, y, width, height]: [u32; 4],
        snapshot: Option<&Texture>,
        textures: &[Texture],
        image: Option<&Texture>,
    ) -> Result<()> {
        let EffectStep::Draw {
            shader,
            vertex,
            fragment,
            target,
            blend,
            vertices,
            ..
        } = step
        else {
            anyhow::bail!("not a draw");
        };
        let pipeline = self.draw_pipeline(device, shader, vertex, fragment, *blend, format)?;
        self.keep(&pipeline);
        encoder.setRenderPipelineState(&pipeline);
        encoder.setScissorRect(MTLScissorRect {
            x: x as usize,
            y: y as usize,
            width: width as usize,
            height: height as usize,
        });
        for (slot, binding) in step.resources().iter().enumerate() {
            match self.resolve(device, binding, *target, snapshot, textures, image)? {
                // SAFETY: As for compute steps. Both stages were given the same slots.
                Resource::Texture(texture) => unsafe {
                    encoder.setFragmentTexture_atIndex(Some(&texture), slot)
                },
                Resource::Sampler(sampler) => unsafe {
                    encoder.setFragmentSamplerState_atIndex(Some(&sampler), slot)
                },
                Resource::Bytes(values) => unsafe {
                    let (bytes, length) =
                        (ptr::NonNull::from(values).cast(), mem::size_of_val(values));
                    encoder.setVertexBytes_length_atIndex(bytes, length, slot);
                    encoder.setFragmentBytes_length_atIndex(bytes, length, slot);
                },
                Resource::Buffer(buffer) => unsafe {
                    encoder.setVertexBuffer_offset_atIndex(Some(&buffer), 0, slot);
                    encoder.setFragmentBuffer_offset_atIndex(Some(&buffer), 0, slot);
                },
            }
        }
        // SAFETY: The vertex shaders take no vertex buffers.
        unsafe {
            encoder.drawPrimitives_vertexStart_vertexCount(
                MTLPrimitiveType::TriangleStrip,
                vertices.start as usize,
                vertices.len(),
            );
        }
        Ok(())
    }

    fn resolve<'a>(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        binding: &'a EffectBinding,
        target: EffectTarget,
        snapshot: Option<&Texture>,
        textures: &[Texture],
        image: Option<&Texture>,
    ) -> Result<Resource<'a>> {
        let texture = |index: usize| textures.get(index).context("no such effect texture");
        let resource = match binding {
            EffectBinding::Frame => {
                Resource::Texture(snapshot.context("the frame isn't available")?.clone())
            }
            EffectBinding::Texture(index) => Resource::Texture(texture(*index)?.clone()),
            EffectBinding::TextureMip(index, mip) => {
                Resource::Texture(mip_view(texture(*index)?, *mip)?)
            }
            EffectBinding::Image(image) => Resource::Texture(
                self.images
                    .get(&Rc::as_ptr(image))
                    .context("effect image wasn't prepared")?
                    .texture
                    .clone(),
            ),
            EffectBinding::Target => match target {
                EffectTarget::Texture { index, mip } => {
                    Resource::Texture(mip_view(texture(index)?, mip)?)
                }
                EffectTarget::Image => {
                    Resource::Texture(image.context("no image to draw to")?.clone())
                }
                EffectTarget::Frame | EffectTarget::Kept => {
                    anyhow::bail!("only a compute step's target is a storage texture")
                }
            },
            EffectBinding::LinearSampler => {
                Resource::Sampler(self.sampler.clone().context("creating effect sampler")?)
            }
            EffectBinding::Uniform(values) | EffectBinding::Storage(values)
                if mem::size_of_val(&**values) <= INLINE_BYTES =>
            {
                Resource::Bytes(values)
            }
            EffectBinding::Uniform(values) | EffectBinding::Storage(values) => {
                // SAFETY: Metal copies the values before the call returns.
                let buffer = unsafe {
                    device.newBufferWithBytes_length_options(
                        ptr::NonNull::from(&**values).cast(),
                        mem::size_of_val(&**values),
                        MTLResourceOptions::StorageModeShared,
                    )
                };
                Resource::Buffer(buffer.context("allocating effect buffer")?)
            }
        };
        match &resource {
            Resource::Texture(texture) => self.keep(texture),
            Resource::Sampler(sampler) => self.keep(sampler),
            Resource::Buffer(buffer) => self.keep(buffer),
            Resource::Bytes(_) => {}
        }
        Ok(resource)
    }

    fn compute_pipeline(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        shader: &EffectShader,
        entry: &'static str,
    ) -> Result<ComputePipeline> {
        let key = (shader.source.as_ptr(), entry);
        if !self.computes.contains_key(&key) {
            let pipeline = self
                .function(device, shader, entry, MTLFunctionType::Kernel)
                .and_then(|function| {
                    device
                        .newComputePipelineStateWithFunction_error(&function)
                        .map_err(|error| anyhow::anyhow!("{error}"))
                })
                .map_err(|error| format!("{}: {entry}: {error:#}", shader.label));
            self.computes.insert(key, pipeline);
        }
        self.computes[&key].clone().map_err(anyhow::Error::msg)
    }

    fn draw_pipeline(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        shader: &EffectShader,
        vertex: &'static str,
        fragment: &'static str,
        blend: EffectBlend,
        format: MTLPixelFormat,
    ) -> Result<RenderPipeline> {
        let key = (shader.source.as_ptr(), vertex, fragment, blend, format);
        if !self.draws.contains_key(&key) {
            let pipeline = self
                .new_draw_pipeline(device, shader, vertex, fragment, blend, format)
                .map_err(|error| format!("{}: {fragment}: {error:#}", shader.label));
            self.draws.insert(key, pipeline);
        }
        self.draws[&key].clone().map_err(anyhow::Error::msg)
    }

    fn new_draw_pipeline(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        shader: &EffectShader,
        vertex: &str,
        fragment: &str,
        blend: EffectBlend,
        format: MTLPixelFormat,
    ) -> Result<RenderPipeline> {
        let descriptor = MTLRenderPipelineDescriptor::new();
        descriptor.setLabel(Some(&NSString::from_str(fragment)));
        let vertex = self.function(device, shader, vertex, MTLFunctionType::Vertex)?;
        let fragment_function =
            self.function(device, shader, fragment, MTLFunctionType::Fragment)?;
        descriptor.setVertexFunction(Some(&vertex));
        descriptor.setFragmentFunction(Some(&fragment_function));
        // SAFETY: Index zero is within the color attachment array.
        let attachment = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
        attachment.setPixelFormat(format);
        if blend == EffectBlend::SourceOver {
            attachment.setBlendingEnabled(true);
            attachment.setSourceRGBBlendFactor(MTLBlendFactor::One);
            attachment.setSourceAlphaBlendFactor(MTLBlendFactor::One);
            attachment.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
            attachment.setDestinationAlphaBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
        }
        device
            .newRenderPipelineStateWithDescriptor_error(&descriptor)
            .map_err(|error| anyhow::anyhow!("{error}"))
    }

    fn function(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        shader: &EffectShader,
        entry: &str,
        kind: MTLFunctionType,
    ) -> Result<Retained<ProtocolObject<dyn objc2_metal::MTLFunction>>> {
        let module = self
            .modules
            .entry(shader.source.as_ptr())
            .or_insert_with(|| {
                compile(device, shader).map_err(|error| format!("{}: {error:#}", shader.label))
            })
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let name = module
            .entry_points
            .get(entry)
            .with_context(|| format!("no entry point {entry}"))?;
        let function = module
            .library
            .newFunctionWithName(&NSString::from_str(name))
            .with_context(|| format!("no function {name}"))?;
        anyhow::ensure!(
            function.functionType() == kind,
            "{entry} is an entry point of another stage"
        );
        Ok(function)
    }
}

enum Resource<'a> {
    Texture(Texture),
    Sampler(Retained<ProtocolObject<dyn MTLSamplerState>>),
    Bytes(&'a [f32]),
    Buffer(Buffer),
}

/// Translates WGSL to Metal's language and compiles it.
fn compile(device: &ProtocolObject<dyn MTLDevice>, shader: &EffectShader) -> Result<Module> {
    let source = shader.half_source.unwrap_or(shader.source);
    let (source, names) = translate(source)?;
    let library = device
        .newLibraryWithSource_options_error(&NSString::from_str(&source), None)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(Module {
        library,
        entry_points: names,
    })
}

fn translate(source: &str) -> Result<(String, HashMap<String, String>)> {
    let module = naga::front::wgsl::parse_str(source)
        .map_err(|error| anyhow::anyhow!("{}", error.emit_to_string(source)))?;
    let info = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::SHADER_FLOAT16,
    )
    .validate(&module)
    .map_err(|error| anyhow::anyhow!("{}", error.emit_to_string(source)))?;
    let resources = msl::EntryPointResources {
        resources: module
            .global_variables
            .iter()
            .filter_map(|(_, variable)| Some((variable.binding?, variable.ty)))
            .map(|(binding, ty)| {
                let slot = binding.binding as msl::Slot;
                let mut target = msl::BindTarget::default();
                match module.types[ty].inner {
                    naga::TypeInner::Image { .. } => target.texture = Some(slot),
                    naga::TypeInner::Sampler { .. } => {
                        target.sampler = Some(msl::BindSamplerTarget::Resource(slot))
                    }
                    _ => target.buffer = Some(slot),
                }
                (binding, target)
            })
            .collect(),
        immediates_buffer: None,
        // Nothing passes the sizes, so a shader that asks for them has to fail here instead of reading garbage.
        sizes_buffer: None,
    };
    let options = msl::Options {
        lang_version: (3, 0),
        per_entry_point_map: module
            .entry_points
            .iter()
            .map(|entry| (entry.name.clone(), resources.clone()))
            .collect(),
        fake_missing_bindings: false,
        zero_initialize_workgroup_memory: false,
        force_loop_bounding: false,
        emit_int_div_checks: false,
        ..Default::default()
    };
    let (source, translation) =
        msl::write_string(&module, &info, &options, &msl::PipelineOptions::default())?;
    let names = module
        .entry_points
        .iter()
        .zip(translation.entry_point_names)
        .map(|(entry, name)| {
            Ok((
                entry.name.clone(),
                name.map_err(|error| anyhow::anyhow!("{error}"))?,
            ))
        })
        .collect::<Result<_>>()?;
    Ok((source, names))
}

fn copy_stale_areas(
    command_buffer: &CommandBuffer,
    frame: &ProtocolObject<dyn MTLTexture>,
    snapshot: &Texture,
    runs: &mut [Run<'_>],
) -> Result<()> {
    let needs_copy = |run: &Run<'_>| {
        run.stale.is_some()
            && run.job.effect.steps[run.next..]
                .iter()
                .take_while(|step| step.target() != EffectTarget::Frame || step.reads_frame())
                .any(EffectStep::reads_frame)
    };
    if !runs.iter().any(needs_copy) {
        return Ok(());
    }
    let encoder = command_buffer
        .blitCommandEncoder()
        .context("creating blit command encoder")?;
    for run in runs.iter_mut().filter(|run| needs_copy(run)) {
        let Some(area) = run.stale.take() else {
            continue;
        };
        let Some([x, y, width, height]) =
            effect_scissor(area, None, frame.width() as u32, frame.height() as u32)
        else {
            continue;
        };
        let origin = MTLOrigin {
            x: x as usize,
            y: y as usize,
            z: 0,
        };
        // SAFETY: The area lies within both textures, which have the same size and format.
        unsafe {
            encoder.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                frame,
                0,
                0,
                origin,
                MTLSize {
                    width: width as usize,
                    height: height as usize,
                    depth: 1,
                },
                snapshot,
                0,
                0,
                origin,
            );
        }
    }
    encoder.endEncoding();
    Ok(())
}

fn validate_texture(texture: &EffectTexture) -> Result<()> {
    let [width, height] = texture.size;
    anyhow::ensure!(
        (1..=MAX_SIZE).contains(&width) && (1..=MAX_SIZE).contains(&height),
        "invalid effect texture size {width}x{height}"
    );
    let max_mips = u32::BITS - width.max(height).leading_zeros();
    anyhow::ensure!(
        (1..=max_mips).contains(&texture.mip_levels),
        "a {width}x{height} texture can't have {} mip levels",
        texture.mip_levels
    );
    Ok(())
}

/// Rejects what Metal would abort the process for, such as a missing mip level.
fn validate(
    textures: &[EffectTexture],
    steps: &[EffectStep],
    image_format: Option<EffectFormat>,
) -> Result<()> {
    for texture in textures {
        validate_texture(texture)?;
    }
    let level = |index: usize, mip: u32| {
        let texture = textures.get(index).context("no such effect texture")?;
        anyhow::ensure!(mip < texture.mip_levels, "no such mip level");
        anyhow::Ok(texture.format)
    };
    for step in steps {
        let bindings = step.bindings();
        anyhow::ensure!(bindings.len() <= MAX_BINDINGS, "too many bindings");
        for (slot, binding) in bindings.iter().enumerate() {
            anyhow::ensure!(
                slot < MAX_SAMPLERS || !matches!(binding, EffectBinding::LinearSampler),
                "a sampler can't be bound at {slot}"
            );
            match binding {
                EffectBinding::Texture(index) => {
                    level(*index, 0)?;
                }
                EffectBinding::TextureMip(index, mip) => {
                    level(*index, *mip)?;
                }
                EffectBinding::Uniform(values) | EffectBinding::Storage(values) => {
                    anyhow::ensure!(!values.is_empty(), "an empty buffer can't be bound")
                }
                EffectBinding::Frame
                | EffectBinding::Image(_)
                | EffectBinding::LinearSampler
                | EffectBinding::Target => {}
            }
        }
        let format = match step.target() {
            EffectTarget::Texture { index, mip } => Some(level(index, mip)?),
            EffectTarget::Image => {
                Some(image_format.context("only an effect image's steps can write an image")?)
            }
            EffectTarget::Kept => {
                let image = step
                    .kept_image()
                    .context("a kept draw's last binding is a kept image")?;
                Some(image.texture.format)
            }
            EffectTarget::Frame => None,
        };
        anyhow::ensure!(
            format != Some(EffectFormat::R8Unorm),
            "an R8Unorm texture can't be written by a step"
        );
        match step {
            EffectStep::Compute {
                target, workgroups, ..
            } => {
                anyhow::ensure!(
                    !matches!(target, EffectTarget::Frame | EffectTarget::Kept),
                    "a compute step can't write the frame or keep an image"
                );
                anyhow::ensure!(!workgroups.contains(&0), "a compute step needs workgroups");
            }
            EffectStep::Draw {
                target,
                area,
                vertices,
                ..
            } => {
                anyhow::ensure!(
                    *target != EffectTarget::Frame || area.is_some(),
                    "a draw to the frame needs an area"
                );
                anyhow::ensure!(!vertices.is_empty(), "a draw needs vertices");
            }
        }
    }
    Ok(())
}

fn effect_render_encoder(
    command_buffer: &CommandBuffer,
    target: &ProtocolObject<dyn MTLTexture>,
    mip: u32,
    clear: bool,
) -> Result<Retained<ProtocolObject<dyn MTLRenderCommandEncoder>>> {
    let descriptor = MTLRenderPassDescriptor::new();
    // SAFETY: Index zero is within the color attachment array.
    let attachment = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
    attachment.setTexture(Some(target));
    attachment.setLevel(mip as usize);
    attachment.setStoreAction(MTLStoreAction::Store);
    attachment.setLoadAction(if clear {
        MTLLoadAction::Clear
    } else {
        MTLLoadAction::Load
    });
    attachment.setClearColor(MTLClearColor {
        red: 0.,
        green: 0.,
        blue: 0.,
        alpha: 0.,
    });
    command_buffer
        .renderCommandEncoderWithDescriptor(&descriptor)
        .context("creating effect render encoder")
}

fn mip_view(texture: &Texture, mip: u32) -> Result<Texture> {
    if texture.mipmapLevelCount() == 1 && mip == 0 {
        return Ok(texture.clone());
    }
    // SAFETY: The view keeps the texture's format and type, and Metal checks the level.
    unsafe {
        texture.newTextureViewWithPixelFormat_textureType_levels_slices(
            texture.pixelFormat(),
            texture.textureType(),
            NSRange::new(mip as usize, 1),
            NSRange::new(0, 1),
        )
    }
    .context("creating a view of a mip level")
}

fn pixel_format(format: EffectFormat) -> MTLPixelFormat {
    match format {
        EffectFormat::Rgba8Unorm => MTLPixelFormat::RGBA8Unorm,
        EffectFormat::Rgba16Float => MTLPixelFormat::RGBA16Float,
        EffectFormat::R32Float => MTLPixelFormat::R32Float,
        EffectFormat::R8Unorm => MTLPixelFormat::R8Unorm,
    }
}

fn new_effect_texture(
    device: &ProtocolObject<dyn MTLDevice>,
    description: &EffectTexture,
) -> Result<Texture> {
    let mut usage = MTLTextureUsage::ShaderRead | MTLTextureUsage::PixelFormatView;
    if description.format != EffectFormat::R8Unorm {
        usage |= MTLTextureUsage::ShaderWrite | MTLTextureUsage::RenderTarget;
    }
    new_texture(
        device,
        description.size.map(|side| side as usize),
        description.mip_levels as usize,
        pixel_format(description.format),
        usage,
        MTLStorageMode::Private,
    )
}

fn new_texture(
    device: &ProtocolObject<dyn MTLDevice>,
    [width, height]: [usize; 2],
    mip_levels: usize,
    format: MTLPixelFormat,
    usage: MTLTextureUsage,
    storage: MTLStorageMode,
) -> Result<Texture> {
    let limit = MAX_SIZE as usize;
    anyhow::ensure!(
        (1..=limit).contains(&width) && (1..=limit).contains(&height) && mip_levels > 0,
        "invalid effect texture size {width}x{height}"
    );
    let descriptor = MTLTextureDescriptor::new();
    // SAFETY: The dimensions are positive and within the device's limits.
    unsafe {
        descriptor.setWidth(width);
        descriptor.setHeight(height);
        descriptor.setMipmapLevelCount(mip_levels);
    }
    descriptor.setPixelFormat(format);
    descriptor.setUsage(usage);
    descriptor.setStorageMode(storage);
    device
        .newTextureWithDescriptor(&descriptor)
        .context("allocating effect texture")
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::test_effects;

    const SIZE: [u32; 2] = [64, 64];
    const AREA: [f32; 4] = [8., 8., 40., 40.];

    #[test]
    fn groups_respect_shared_kept_images() {
        let kept = test_effects::kept_image([16, 64]);
        let left_writer = test_effects::keep(kept.clone());
        let left_reader = test_effects::image_over(kept.clone(), [0., 0., 16., 64.], SIZE);
        let right_reader = test_effects::image_over(kept.clone(), [32., 0., 16., 64.], SIZE);
        let mut right_writer = test_effects::keep(kept);
        right_writer.bounds = right_reader.bounds;
        let mut independent_writer = test_effects::keep(test_effects::kept_image([16, 64]));
        independent_writer.bounds.origin.x = ScaledPixels(20.);
        independent_writer.bounds.size.width = ScaledPixels(8.);

        let [
            left_writer,
            left_reader,
            right_reader,
            right_writer,
            independent_writer,
        ] = [
            &left_writer,
            &left_reader,
            &right_reader,
            &right_writer,
            &independent_writer,
        ]
        .map(|effect| Job {
            clip: ContentMask {
                bounds: effect.bounds,
            },
            effect,
        });

        for (left, right, expected) in [
            (left_writer, right_reader, &[1, 1][..]),
            (left_reader, right_writer, &[1, 1]),
            (left_writer, right_writer, &[1, 1]),
            (left_reader, right_reader, &[2]),
            (left_writer, independent_writer, &[2]),
        ] {
            let sizes: Vec<_> = job_groups(&[left, right]).map(<[_]>::len).collect();
            assert_eq!(sizes, expected);
        }
        let sizes: Vec<_> = job_groups(&[left_writer, independent_writer, right_reader])
            .map(<[_]>::len)
            .collect();
        assert_eq!(sizes, [2, 1]);
    }

    const FILL_TEXTURE: EffectShader = EffectShader {
        label: "test_fill_texture",
        source: "
            @group(0) @binding(0) var target_texture: texture_storage_2d<rgba8unorm, write>;

            @compute @workgroup_size(8, 8)
            fn fill(@builtin(global_invocation_id) id: vec3<u32>) {
                textureStore(target_texture, id.xy, vec4<f32>(1.0, 0.0, 0.0, 1.0));
            }
        ",
        half_source: None,
    };

    const SAMPLE_TEXTURE: EffectShader = EffectShader {
        label: "test_sample_texture",
        source: "
            @group(0) @binding(0) var source: texture_2d<f32>;

            @vertex
            fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
                let corner = vec2<f32>(f32(index & 1u), f32(index >> 1u));
                return vec4<f32>(corner * 2.0 - 1.0, 0.0, 1.0);
            }

            @fragment
            fn fragment(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
                return textureLoad(source, vec2<i32>(position.xy), 0);
            }
        ",
        half_source: None,
    };

    fn frame_texture(renderer: &MetalRenderer, storage: MTLStorageMode) -> Result<Texture> {
        new_texture(
            &renderer.device,
            [64, 64],
            1,
            MTLPixelFormat::BGRA8Unorm,
            MTLTextureUsage::ShaderRead | MTLTextureUsage::RenderTarget,
            storage,
        )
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

    fn background() -> Scene {
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0., 0., 64., 64., gpui::red()));
        scene.insert_primitive(quad(16., 4., 16., 56., gpui::blue()));
        scene
    }

    fn effect_primitive(effect: BackdropEffect) -> gpui::PaintCustom {
        let clip = ContentMask {
            bounds: effect.bounds,
        };
        gpui::PaintCustom::backdrop_effect(Rc::new(effect), clip)
    }

    /// Draws `scene` into `frame`, then calls `after` in the same command buffer, and reads the pixels.
    fn draw(
        renderer: &mut MetalRenderer,
        scene: &mut Scene,
        frame: &Texture,
        after: impl FnOnce(&CommandBuffer) -> Result<()>,
    ) -> Result<Vec<u8>> {
        scene.finish();
        let command_buffer = renderer
            .command_queue
            .commandBuffer()
            .context("command buffer")?;
        renderer.encode_scene(
            scene,
            frame,
            gpui::size(DevicePixels(64), DevicePixels(64)),
            &command_buffer,
        )?;
        after(&command_buffer)?;
        read(renderer, &command_buffer, frame)
    }

    /// Commits `command_buffer` with a copy of `frame` at its end, and returns the pixels.
    fn read(
        renderer: &MetalRenderer,
        command_buffer: &CommandBuffer,
        frame: &Texture,
    ) -> Result<Vec<u8>> {
        // SAFETY: The buffer holds 64 rows of 64 BGRA pixels.
        let buffer = renderer
            .device
            .newBufferWithLength_options(64 * 64 * 4, MTLResourceOptions::StorageModeShared)
            .context("read buffer")?;
        let blit = command_buffer.blitCommandEncoder().context("blit")?;
        // SAFETY: The region is the whole texture and fits the buffer.
        unsafe {
            blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(
                frame,
                0,
                0,
                MTLOrigin { x: 0, y: 0, z: 0 },
                MTLSize { width: 64, height: 64, depth: 1 },
                &buffer,
                0,
                64 * 4,
                64 * 64 * 4,
            );
        }
        blit.endEncoding();
        command_buffer.commit();
        command_buffer.waitUntilCompleted();
        anyhow::ensure!(
            command_buffer.status() == MTLCommandBufferStatus::Completed,
            "{:?}",
            command_buffer.error()
        );
        // SAFETY: The GPU is done with the buffer, which has this length.
        Ok(unsafe {
            std::slice::from_raw_parts(buffer.contents().as_ptr().cast::<u8>(), 64 * 64 * 4)
        }
        .to_vec())
    }

    fn bgra(pixels: &[u8], x: usize, y: usize) -> &[u8] {
        &pixels[(y * 64 + x) * 4..][..4]
    }

    fn effects() -> [fn() -> BackdropEffect; 3] {
        [
            || test_effects::inversion(AREA, SIZE),
            || test_effects::channel_rotation(AREA, SIZE),
            || test_effects::image_over(test_effects::green_image(), AREA, SIZE),
        ]
    }

    #[test]
    fn an_effect_encoded_over_a_texture_equals_the_effect_in_a_scene() -> Result<()> {
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let mut storages = vec![MTLStorageMode::Private];
        if renderer.is_apple_gpu {
            storages.push(MTLStorageMode::Shared);
        }
        for storage in storages {
            let mut encoder = EffectRenderer::new(&renderer.device);
            for effect in effects() {
                let frame = frame_texture(&renderer, storage)?;
                let mut scene = background();
                scene.insert_primitive(effect_primitive(effect()));
                let in_scene = draw(&mut renderer, &mut scene, &frame, |_| Ok(()))?;

                let frame = frame_texture(&renderer, storage)?;
                let over_texture = draw(&mut renderer, &mut background(), &frame, |commands| {
                    encoder.encode(&effect(), &frame, commands)
                })?;
                let plain = draw(&mut renderer, &mut background(), &frame, |_| Ok(()))?;
                assert!(in_scene != plain, "the effect drew nothing");
                assert!(in_scene == over_texture, "{storage:?}");
            }
        }
        Ok(())
    }

    #[test]
    fn a_command_buffer_that_retains_nothing_can_run_an_effect() -> Result<()> {
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let clear = draw(&mut renderer, &mut background(), &frame, |_| Ok(()))?;
        let command_buffer = renderer
            .command_queue
            .commandBufferWithUnretainedReferences()
            .context("command buffer")?;
        let mut encoder = EffectRenderer::new(&renderer.device);
        let image = test_effects::green_image();
        encoder.encode(
            &test_effects::image_over(image, AREA, SIZE),
            &frame,
            &command_buffer,
        )?;
        drop(encoder);
        let pixels = read(&renderer, &command_buffer, &frame)?;
        assert!(pixels != clear);
        assert_eq!(bgra(&pixels, 12, 12), [0, 255, 0, 255]);
        Ok(())
    }

    #[test]
    fn an_image_whose_command_buffer_was_dropped_is_written_again() -> Result<()> {
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let mut encoder = EffectRenderer::new(&renderer.device);
        let image = test_effects::green_image();
        let effect = test_effects::image_over(image, AREA, SIZE);
        let dropped = renderer
            .command_queue
            .commandBuffer()
            .context("command buffer")?;
        encoder.encode(&effect, &frame, &dropped)?;
        let pixels = draw(&mut renderer, &mut background(), &frame, |commands| {
            encoder.encode(&effect, &frame, commands)
        })?;
        assert_eq!(bgra(&pixels, 12, 12), [0, 255, 0, 255]);
        Ok(())
    }

    #[test]
    fn snapshots_are_only_pooled_for_frame_readers() -> Result<()> {
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let mut encoder = EffectRenderer::new(&renderer.device);

        let image_pixels = draw(&mut renderer, &mut background(), &frame, |commands| {
            encoder.encode(
                &test_effects::image_over(test_effects::green_image(), AREA, SIZE),
                &frame,
                commands,
            )
        })?;
        assert_eq!(encoder.pooled().1, 0);
        assert_eq!(bgra(&image_pixels, 12, 12), [0, 255, 0, 255]);

        let bounds = Bounds {
            origin: gpui::point(ScaledPixels(AREA[0]), ScaledPixels(AREA[1])),
            size: gpui::size(ScaledPixels(AREA[2]), ScaledPixels(AREA[3])),
        };
        let compute_draw = BackdropEffect {
            bounds,
            textures: vec![EffectTexture {
                size: SIZE,
                format: EffectFormat::Rgba8Unorm,
                mip_levels: 1,
            }],
            steps: vec![
                EffectStep::Compute {
                    shader: FILL_TEXTURE,
                    entry: "fill",
                    bindings: vec![EffectBinding::Target],
                    target: EffectTarget::Texture { index: 0, mip: 0 },
                    workgroups: [8, 8],
                },
                EffectStep::Draw {
                    shader: SAMPLE_TEXTURE,
                    vertex: "vertex",
                    fragment: "fragment",
                    bindings: vec![EffectBinding::Texture(0)],
                    target: EffectTarget::Frame,
                    blend: EffectBlend::Replace,
                    vertices: 0..4,
                    area: Some(bounds),
                },
            ],
        };
        let compute_pixels = draw(&mut renderer, &mut background(), &frame, |commands| {
            encoder.encode(&compute_draw, &frame, commands)
        })?;
        assert_eq!(encoder.pooled().1, (64 * 64 * 4) as u64);
        assert_eq!(bgra(&compute_pixels, 12, 12), [0, 0, 255, 255]);

        let frame_pixels = draw(&mut renderer, &mut background(), &frame, |commands| {
            encoder.encode(&test_effects::inversion(AREA, SIZE), &frame, commands)
        })?;
        assert!(encoder.pooled().1 >= (64 * 64 * 4 * 2) as u64);
        assert_ne!(frame_pixels, compute_pixels);
        Ok(())
    }

    #[test]
    fn temporaries_are_reused_and_bounded() -> Result<()> {
        let renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let mut encoder = EffectRenderer::new(&renderer.device);
        let effect = |side: u32| {
            let mut effect = test_effects::channel_rotation(AREA, SIZE);
            effect.textures.push(EffectTexture {
                size: [side, side],
                format: EffectFormat::Rgba16Float,
                mip_levels: 1,
            });
            effect
        };
        let encode = |encoder: &mut EffectRenderer, side: u32| -> Result<()> {
            let command_buffer = renderer
                .command_queue
                .commandBuffer()
                .context("command buffer")?;
            encoder.encode(&effect(side), &frame, &command_buffer)?;
            command_buffer.commit();
            Ok(())
        };
        for _ in 0..3 {
            for side in [32, 48, 64] {
                encode(&mut encoder, side)?;
            }
        }
        // The snapshot, the rotation's texture and one of each of the three sizes.
        assert_eq!(encoder.pooled().0, 5);

        // Each of these textures is 8 to 32 MiB.
        for side in 0..40 {
            encode(&mut encoder, 1024 + side * 25)?;
            assert!(encoder.pooled().1 <= POOL_BYTES, "{:?}", encoder.pooled());
        }
        for _ in 0..=IDLE_ENCODES {
            encode(&mut encoder, 32)?;
        }
        assert_eq!(encoder.pooled().0, 3);
        Ok(())
    }

    #[test]
    fn r8_unorm_is_read_only() -> Result<()> {
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let mut encoder = EffectRenderer::new(&renderer.device);
        let texture = EffectTexture {
            size: SIZE,
            format: EffectFormat::R8Unorm,
            mip_levels: 1,
        };
        let pixels = Rc::new(EffectImage {
            texture,
            contents: EffectContents::Pixels(vec![128; 64 * 64]),
        });
        let mut effect = test_effects::channel_rotation(AREA, SIZE);
        effect.textures[0] = texture;
        let mut compute = effect.steps.remove(0);
        if let EffectStep::Compute { bindings, .. } = &mut compute {
            bindings[0] = EffectBinding::Image(pixels.clone());
        }
        let copy = test_effects::image_over(pixels, AREA, SIZE);
        let commands = renderer
            .command_queue
            .commandBuffer()
            .context("command buffer")?;
        for mut step in [compute, copy.steps[0].clone()] {
            let set_target = |step: &mut EffectStep, output| match step {
                EffectStep::Compute { target, .. } | EffectStep::Draw { target, .. } => {
                    *target = output
                }
            };
            set_target(&mut step, EffectTarget::Texture { index: 0, mip: 0 });
            let write = BackdropEffect {
                bounds: effect.bounds,
                textures: vec![texture],
                steps: vec![step.clone()],
            };
            let error = encoder
                .encode(&write, &frame, &commands)
                .expect_err("R8Unorm texture write");
            assert!(error.to_string().contains("R8Unorm"), "{error:#}");

            set_target(&mut step, EffectTarget::Image);
            let image = Rc::new(EffectImage {
                texture,
                contents: EffectContents::Steps {
                    textures: Vec::new(),
                    steps: vec![step],
                },
            });
            let write = test_effects::image_over(image, AREA, SIZE);
            let error = encoder
                .encode(&write, &frame, &commands)
                .expect_err("R8Unorm image write");
            assert!(error.to_string().contains("R8Unorm"), "{error:#}");
        }

        effect.steps.extend(copy.steps);
        let result = draw(&mut renderer, &mut background(), &frame, |commands| {
            encoder.encode(&effect, &frame, commands)
        })?;
        assert_eq!(bgra(&result, 20, 20), [0, 0, 128, 255]);
        let usage = new_effect_texture(&renderer.device, &texture)?.usage();
        assert!(!usage.intersects(MTLTextureUsage::ShaderWrite | MTLTextureUsage::RenderTarget));
        Ok(())
    }

    #[test]
    fn invalid_input_is_an_error() -> Result<()> {
        let renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let mut encoder = EffectRenderer::new(&renderer.device);
        let command_buffer = || {
            renderer
                .command_queue
                .commandBuffer()
                .context("command buffer")
        };
        let effect = test_effects::inversion(AREA, SIZE);

        let committed = command_buffer()?;
        committed.commit();
        assert!(encoder.encode(&effect, &frame, &committed).is_err());

        let read_only = new_texture(
            &renderer.device,
            [64, 64],
            1,
            MTLPixelFormat::BGRA8Unorm,
            MTLTextureUsage::ShaderRead,
            MTLStorageMode::Private,
        )?;
        assert!(
            encoder
                .encode(&effect, &read_only, &*command_buffer()?)
                .is_err()
        );

        let broken: [fn(&mut BackdropEffect); 3] = [
            |effect| effect.textures[0].mip_levels = 8,
            |effect| effect.textures.clear(),
            |effect| {
                if let Some(EffectStep::Compute { entry, .. }) = effect.steps.first_mut() {
                    *entry = "missing";
                }
            },
        ];
        for break_it in broken {
            let mut effect = test_effects::channel_rotation(AREA, SIZE);
            break_it(&mut effect);
            assert!(
                encoder
                    .encode(&effect, &frame, &*command_buffer()?)
                    .is_err()
            );
        }

        // These would reach Metal as bindings that it rejects by aborting.
        let mut drawn_to_image = test_effects::inversion(AREA, SIZE);
        let mut computed_to_image = test_effects::channel_rotation(AREA, SIZE);
        for effect in [&mut drawn_to_image, &mut computed_to_image] {
            match effect.steps.first_mut() {
                Some(EffectStep::Compute { target, .. } | EffectStep::Draw { target, .. }) => {
                    *target = EffectTarget::Image
                }
                None => anyhow::bail!("an effect without steps"),
            }
        }
        let mut many_samplers = test_effects::inversion(AREA, SIZE);
        if let Some(EffectStep::Draw { bindings, .. }) = many_samplers.steps.first_mut() {
            bindings.resize(17, EffectBinding::LinearSampler);
        }
        for (effect, reason) in [
            (drawn_to_image, "write an image"),
            (computed_to_image, "write an image"),
            (many_samplers, "sampler can't be bound at 16"),
        ] {
            let error = encoder
                .encode(&effect, &frame, &*command_buffer()?)
                .expect_err(reason);
            assert!(format!("{error:#}").contains(reason), "{error:#}");
        }
        Ok(())
    }

    #[test]
    fn an_effect_and_a_backdrop_blur_share_a_scene() -> Result<()> {
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let mut scene = background();
        scene.insert_primitive(effect_primitive(test_effects::inversion(AREA, SIZE)));
        renderer.paint_backdrop(
            &mut scene,
            gpui::CustomPass {
                bounds: quad(0., 0., 64., 64., gpui::red()).bounds,
                content_mask: quad(0., 0., 64., 64., gpui::red()).content_mask,
                source: "#include <metal_stdlib>
                    using namespace metal;
                    struct Out { float4 position [[position]]; };
                    vertex Out test_vertex(uint id [[vertex_id]]) {
                        float2 corner = float2((id << 1) & 2, id & 2);
                        return {float4(corner * 2 - 1, 0, 1)};
                    }
                    fragment float4 test_fragment(Out in [[stage_in]]) { return float4(0); }",
                vertex: "test_vertex",
                fragment: "test_fragment",
                uniforms: &[0.],
                vertices: &[],
                vertex_count: 3,
            },
            BackdropBlur {
                sigma: 2.,
                linear: false,
            },
            None,
        )?;
        scene.insert_primitive(quad(40., 40., 8., 8., gpui::rgb(0x00ff00).into()));
        let pixels = draw(&mut renderer, &mut scene, &frame, |_| Ok(()))?;
        // Cyan where the effect inverted red, and the quad above both passes.
        assert_eq!(bgra(&pixels, 12, 12), [255, 255, 0, 255]);
        assert_eq!(bgra(&pixels, 44, 44), [0, 255, 0, 255]);
        Ok(())
    }

    #[test]
    fn a_damaged_frame_with_an_effect_is_drawn_in_full() -> Result<()> {
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let size = gpui::size(DevicePixels(64), DevicePixels(64));
        let scene = |color: gpui::Hsla| {
            let mut scene = Scene::default();
            scene.insert_primitive(quad(0., 0., 64., 64., color));
            scene.insert_primitive(effect_primitive(test_effects::inversion(AREA, SIZE)));
            scene.finish();
            scene
        };
        renderer
            .render_scene_damaged(&scene(gpui::red()), size, None)?
            .waitUntilCompleted();
        let damage = Bounds {
            origin: gpui::point(DevicePixels(0), DevicePixels(0)),
            size: gpui::size(DevicePixels(12), DevicePixels(12)),
        };
        renderer
            .render_scene_damaged(&scene(gpui::blue()), size, Some(damage))?
            .waitUntilCompleted();
        let damaged = renderer.read_headless_image()?;
        let full = renderer.render_scene_to_image(&scene(gpui::blue()), size)?;
        assert!(damaged == full);
        Ok(())
    }
}
