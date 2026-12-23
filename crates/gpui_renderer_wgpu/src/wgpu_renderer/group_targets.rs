use gpui::{Bounds, CompositeGroup, ScaledPixels};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) struct GroupTarget {
    id: u64,
    texture: wgpu::Texture,
}

struct RetiredGroupTargets {
    done: Arc<AtomicBool>,
    targets: Vec<GroupTarget>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct GroupTargetFrame {
    pub(super) id: u64,
    pub(super) width: u32,
    pub(super) height: u32,
}

pub(super) struct GroupTargetPool {
    next_id: u64,
    live: Vec<GroupTarget>,
    retired: Vec<RetiredGroupTargets>,
    free: Vec<GroupTarget>,
    last_frame: Vec<GroupTargetFrame>,
    last_submission: Option<wgpu::SubmissionIndex>,
    hold_retirement: bool,
}

impl GroupTargetPool {
    pub(super) fn new() -> Self {
        Self {
            next_id: 1,
            live: Vec::new(),
            retired: Vec::new(),
            free: Vec::new(),
            last_frame: Vec::new(),
            last_submission: None,
            hold_retirement: false,
        }
    }

    pub(super) fn prepare(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        max_texture_size: u32,
        groups: &[CompositeGroup],
    ) -> anyhow::Result<()> {
        if !self.hold_retirement {
            self.reclaim(device, false)?;
        }
        if !self.live.is_empty() {
            self.free.append(&mut self.live);
        }
        self.last_frame.clear();
        let mut available = self.free.len();
        for group in groups {
            if group.hidden {
                continue;
            }
            let Some((width, height)) = group_target_extent(group.visible_bounds, max_texture_size)
            else {
                continue;
            };
            let id = if let Some(index) = self.free[..available].iter().position(|target| {
                target.texture.width() == width && target.texture.height() == height
            }) {
                available -= 1;
                self.free.swap(index, available);
                self.free[available].id
            } else {
                0
            };
            self.last_frame.push(GroupTargetFrame { id, width, height });
        }
        self.free.drain(..available);
        for index in 0..self.last_frame.len() {
            let frame = self.last_frame[index];
            let target = if frame.id == 0 {
                let target = self.create_target(device, format, frame.width, frame.height);
                self.last_frame[index].id = target.id;
                target
            } else {
                self.free.pop().expect("reserved group target")
            };
            self.live.push(target);
        }
        Ok(())
    }

    pub(super) fn retire_submitted(&mut self, queue: &wgpu::Queue) {
        if self.live.is_empty() {
            return;
        }
        let done = Arc::new(AtomicBool::new(false));
        queue.on_submitted_work_done({
            let done = Arc::clone(&done);
            move || {
                done.store(true, Ordering::Release);
            }
        });
        self.retired.push(RetiredGroupTargets {
            done,
            targets: std::mem::take(&mut self.live),
        });
    }

    pub(super) fn note_submission(&mut self, submission: Option<wgpu::SubmissionIndex>) {
        self.last_submission = submission;
    }

    pub(super) fn release_unsubmitted(&mut self) {
        self.free.append(&mut self.live);
        self.last_frame.clear();
    }

    pub(super) fn reclaim(&mut self, device: &wgpu::Device, wait: bool) -> anyhow::Result<()> {
        let waited = if wait {
            device
                .poll(wgpu::PollType::Wait {
                    submission_index: self.last_submission.clone(),
                    timeout: Some(std::time::Duration::from_secs(30)),
                })
                .map_err(|error| anyhow::anyhow!("waiting for WGPU group targets: {error}"))?
                .wait_finished()
        } else {
            let _ = device.poll(wgpu::PollType::Poll);
            false
        };
        let mut pending = Vec::new();
        for batch in self.retired.drain(..) {
            // Последняя отправка этого пула покрывает все его кадры. Обработчик
            // общей очереди может ждать и более позднюю работу другого окна.
            if waited || batch.done.load(Ordering::Acquire) {
                self.free.extend(batch.targets);
            } else {
                pending.push(batch);
            }
        }
        self.retired = pending;
        if wait {
            self.hold_retirement = false;
        }
        Ok(())
    }

    pub(super) fn release_unused(&mut self, device: &wgpu::Device) {
        let _ = device.poll(wgpu::PollType::Poll);
        self.retired
            .retain(|batch| !batch.done.load(Ordering::Acquire));
        self.free.clear();
        self.last_frame.clear();
    }

    #[cfg(test)]
    pub(super) fn hold_retirement(&mut self) {
        self.hold_retirement = true;
    }

    #[cfg(test)]
    pub(super) fn last_frame(&self) -> &[GroupTargetFrame] {
        &self.last_frame
    }

    #[cfg(test)]
    pub(super) fn last_frame_bytes(&self) -> u64 {
        self.last_frame.iter().fold(0, |bytes, target| {
            bytes.saturating_add(u64::from(target.width) * u64::from(target.height) * 4)
        })
    }

    #[cfg(test)]
    pub(super) fn cached_target_count(&self) -> usize {
        self.live.len()
            + self.free.len()
            + self
                .retired
                .iter()
                .map(|batch| batch.targets.len())
                .sum::<usize>()
    }

    fn create_target(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
    ) -> GroupTarget {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("composite_group_target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        GroupTarget { id, texture }
    }
}

pub(super) fn group_target_extent(
    bounds: Bounds<ScaledPixels>,
    max_texture_size: u32,
) -> Option<(u32, u32)> {
    if bounds.is_empty() || max_texture_size == 0 {
        return None;
    }
    let width = bounds.size.width.0.ceil();
    let height = bounds.size.height.0.ceil();
    if !width.is_finite() || !height.is_finite() || width < 1.0 || height < 1.0 {
        return None;
    }
    Some((
        (width as u32).min(max_texture_size).max(1),
        (height as u32).min(max_texture_size).max(1),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, size};

    fn bounds(width: f32, height: f32) -> Bounds<ScaledPixels> {
        Bounds {
            origin: point(ScaledPixels(0.), ScaledPixels(0.)),
            size: size(ScaledPixels(width), ScaledPixels(height)),
        }
    }

    #[test]
    fn group_target_extent_ceils_visible_bounds() {
        assert_eq!(group_target_extent(bounds(10.2, 4.1), 8192), Some((11, 5)));
        assert_eq!(group_target_extent(bounds(0., 8.), 8192), None);
        assert_eq!(
            group_target_extent(bounds(9000., 8.), 8192),
            Some((8192, 8))
        );
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn resizing_groups_preserves_matches_after_misses_in_paint_order() -> anyhow::Result<()> {
        let (context, format) = crate::WgpuContext::new_headless()?;
        let mut pool = GroupTargetPool::new();
        let group = |width| CompositeGroup {
            clip: None,
            opacity: 0.75,
            content_bounds: bounds(width, 10.),
            visible_bounds: bounds(width, 10.),
            hidden: false,
            depth: 1,
            parent: None,
        };
        let draw = |pool: &mut GroupTargetPool, widths: &[f32]| -> anyhow::Result<Vec<u64>> {
            let groups: Vec<_> = widths.iter().copied().map(group).collect();
            pool.prepare(&context.device, format, 8192, &groups)?;
            let ids: Vec<_> = pool.live.iter().map(|target| target.id).collect();
            assert_eq!(pool.cached_target_count(), groups.len());
            assert!(
                ids.iter()
                    .copied()
                    .eq(pool.last_frame().iter().map(|entry| entry.id))
            );
            Ok(ids)
        };
        let old = draw(&mut pool, &[12., 24., 36., 48.])?;
        let new = draw(&mut pool, &[60., 36., 72., 12., 36.])?;
        assert_eq!(new[1], old[2]);
        assert_eq!(new[3], old[0]);
        for i in [0, 2, 4] {
            assert!(!old.contains(&new[i]));
        }
        let mut unique = new;
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), 5);
        Ok(())
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn waiting_for_group_targets_does_not_depend_on_a_later_callback() -> anyhow::Result<()> {
        let (context, format) = crate::WgpuContext::new_headless()?;
        let mut pool = GroupTargetPool::new();
        let target = pool.create_target(&context.device, format, 8, 8);
        pool.note_submission(context.queue.submit([]));
        assert!(pool.last_submission.is_some());
        // Между отправкой кадра и регистрацией обработчика другое окно
        // может отправить свою работу в ту же очередь.
        pool.retired.push(RetiredGroupTargets {
            done: Arc::new(AtomicBool::new(false)),
            targets: vec![target],
        });

        pool.reclaim(&context.device, false)?;
        assert!(pool.free.is_empty());
        pool.reclaim(&context.device, true)?;
        assert_eq!(pool.free.len(), 1);
        assert!(pool.retired.is_empty());
        Ok(())
    }
}
