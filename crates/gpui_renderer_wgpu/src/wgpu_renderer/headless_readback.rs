use super::WgpuHeadlessRenderer;
use anyhow::{Context as _, Result, ensure};
use std::time::Duration;

impl WgpuHeadlessRenderer {
    pub(super) fn read_image_with_limit(&mut self, limit: u64) -> Result<gpui::BgraImage> {
        let texture = &self
            .render_target
            .as_ref()
            .context("Headless render target was not created")?
            .texture;
        let (width, height) = (texture.width(), texture.height());
        let row = width.checked_mul(4).context("Image row size overflowed")?;
        let stride = row
            .checked_next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            .context("Padded image row size overflowed")?;
        ensure!(stride > 0 && height > 0, "Empty headless render target");
        let rows = limit.min(isize::MAX as u64) / u64::from(stride);
        if rows >= u64::from(height) {
            return self.read_image();
        }
        ensure!(
            rows > 0,
            "One padded row needs {stride} bytes, limit is {limit}"
        );

        // Равномерные полосы уменьшают размер буфера при том же числе копирований.
        let copies = height.div_ceil(rows as u32);
        let rows_per_copy = height.div_ceil(copies);
        let image = self.read_strips(texture, row, stride, rows_per_copy);
        self.check_gpu_errors()?;
        image
    }

    fn read_strips(
        &self,
        texture: &wgpu::Texture,
        row: u32,
        stride: u32,
        rows_per_copy: u32,
    ) -> Result<gpui::BgraImage> {
        let (width, height) = (texture.width(), texture.height());
        let capacity = isize::try_from(u64::from(row) * u64::from(height))
            .context("Image size exceeds addressable memory")?;
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(capacity as usize)?;
        let device = &self.core.resources.device;
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("headless_readback_strip"),
            size: u64::from(stride) * u64::from(rows_per_copy),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        for y in (0..height).step_by(rows_per_copy as usize) {
            let count = rows_per_copy.min(height - y);
            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("headless_readback_strip"),
            });
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    origin: wgpu::Origin3d { x: 0, y, z: 0 },
                    ..texture.as_image_copy()
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(stride),
                        rows_per_image: Some(count),
                    },
                },
                wgpu::Extent3d {
                    width,
                    height: count,
                    depth_or_array_layers: 1,
                },
            );
            let bytes = u64::from(stride) * u64::from(count);
            let (sender, receiver) = std::sync::mpsc::channel();
            encoder.map_buffer_on_submit(&buffer, wgpu::MapMode::Read, ..bytes, move |result| {
                if sender.send(result).is_err() {
                    log::error!("Headless readback receiver dropped before mapping completed");
                }
            });
            let submission = self
                .core
                .resources
                .queue
                .submit([encoder.finish()])
                .context("Headless readback submission did not start")?;
            let timeout = Duration::from_secs(30);
            device.poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(timeout),
            })?;
            receiver
                .recv_timeout(timeout)
                .context("Waiting for headless readback")??;
            {
                let data = buffer.slice(..bytes).get_mapped_range()?;
                for line in data.chunks_exact(stride as usize) {
                    pixels.extend_from_slice(&line[..row as usize]);
                }
            }
            buffer.unmap();
        }
        if texture.format() == wgpu::TextureFormat::Rgba8Unorm {
            for pixel in pixels.chunks_exact_mut(4) {
                pixel.swap(0, 2);
            }
        }
        gpui::BgraImage::from_bgra(width, height, pixels)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use gpui::{
        Bounds, ContentMask, DevicePixels, PlatformHeadlessRenderer, Quad, Scene, point, rgb, size,
    };

    #[test]
    fn headless_readback_preserves_padded_rows_and_the_last_partial_strip() -> Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let mut scene = Scene::default();
        let colors = [0xff0000, 0x0000ff, 0x00ff00, 0x000000, 0x00ffff];
        for (row, color) in colors.into_iter().enumerate() {
            let bounds = Bounds {
                origin: point(0.0.into(), (row as f32).into()),
                size: size(3.0.into(), 1.0.into()),
            };
            scene.insert_primitive(Quad {
                bounds,
                content_mask: ContentMask { bounds },
                background: rgb(color).into(),
                ..Quad::default()
            });
        }
        scene.finish();
        let expected =
            renderer.render_scene_to_image(&scene, size(DevicePixels(3), DevicePixels(5)))?;
        let stride = u64::from(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        assert!(renderer.read_image_with_limit(stride - 1).is_err());
        for rows in [1, 2, 4, 5] {
            let image = renderer.read_image_with_limit(rows * stride)?;
            assert_eq!(image, expected);
        }
        Ok(())
    }
}
