use super::{Scissor, WgpuRendererCore};
use anyhow::Result;
use gpui::{
    Bounds, Corners, DevicePixels, Edges, FrameTarget, MAX_DAMAGE_REGIONS, Quad, Scene, Size,
};
use smallvec::{SmallVec, smallvec};

/// The last frame of a window that is drawn without a GPU.
///
/// The contents of an acquired surface texture are undefined, so what stays the same between
/// frames has to be kept elsewhere.
pub(super) struct KeptFrame {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
}

impl KeptFrame {
    fn new(device: &wgpu::Device, format: wgpu::TextureFormat, size: wgpu::Extent3d) -> Self {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("kept_frame"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        Self { texture, view }
    }
}

/// When at least this share of a window changed, copying the kept frame costs more than drawing
/// the unchanged rest again.
const MOSTLY_CHANGED: f64 = 0.875;

impl WgpuRendererCore {
    /// Draws `scene` to `target`, but only shades what changed since the last call.
    ///
    /// A frame is kept from the second one in a row that changes little, until two in a row
    /// change most of the window, as in a scrolling one. Without a kept frame, everything is
    /// drawn to the target itself.
    pub(super) fn render_changes(
        &mut self,
        scene: &Scene,
        target: &wgpu::Texture,
        target_view: &wgpu::TextureView,
        clear_color: wgpu::Color,
    ) -> Result<()> {
        let extent = target.size();
        let size = Size {
            width: DevicePixels(extent.width as i32),
            height: DevicePixels(extent.height as i32),
        };
        let damage = self.damage.advance(
            scene,
            &self.atlas.take_changes(),
            FrameTarget {
                width: extent.width,
                height: extent.height,
                clear_color: [clear_color.r, clear_color.g, clear_color.b, clear_color.a]
                    .map(|channel| channel as f32),
            },
            1,
        );
        let regions = damage.separate_regions();
        let changed = regions.iter().map(|region| region.area()).sum::<i64>() as f64;
        let mostly_changed =
            changed >= MOSTLY_CHANGED * f64::from(extent.width) * f64::from(extent.height);
        let last_mostly_changed = std::mem::replace(&mut self.mostly_changed, mostly_changed);

        // Taken out until the frame is drawn, so that the one after a failure starts over.
        let kept = self
            .kept_frame
            .take()
            .filter(|kept| kept.texture.size() == extent);
        // One frame says little about the next one, but two alike do.
        let keep = if mostly_changed == last_mostly_changed {
            !mostly_changed
        } else {
            kept.is_some()
        };
        if !keep {
            return self.render_frame(scene, target, target_view, size, clear_color, None);
        }
        let (kept, regions) = match kept {
            Some(kept) => (kept, Some(regions)),
            None => {
                let device = &self.resources.device;
                (KeptFrame::new(device, self.target_format, extent), None)
            }
        };
        let regions = regions.map(|regions| {
            regions
                .into_iter()
                .map(Bounds::from)
                .collect::<SmallVec<[_; MAX_DAMAGE_REGIONS]>>()
        });
        self.render_frame_damaged(
            scene,
            &kept.texture,
            &kept.view,
            size,
            clear_color,
            regions.as_deref(),
            Some(target),
            None,
        )?;
        self.kept_frame = Some(kept);
        Ok(())
    }
}

/// Limits how finely [`uncovered`] cuts a region.
const MAX_UNCOVERED: usize = 8;

/// The parts of `scissor` that opaque rectangles leave open, so that what was there before
/// would show through. Clearing only them saves most of the work, because the background of
/// a window usually covers everything.
pub(super) fn uncovered(quads: &[Quad], scissor: Scissor) -> SmallVec<[Scissor; MAX_UNCOVERED]> {
    let (x, y, width, height) = scissor;
    // Left, top, right and bottom edges.
    let region = [x as f32, y as f32, (x + width) as f32, (y + height) as f32];
    let mut open: SmallVec<[[f32; 4]; MAX_UNCOVERED]> = smallvec![region];
    for quad in quads {
        if open.is_empty() {
            break;
        }
        let is_opaque = quad
            .background
            .as_solid()
            .is_some_and(|color| color.a >= 1.0)
            && quad.corner_radii == Corners::default()
            && quad.border_widths == Edges::default();
        if !is_opaque {
            continue;
        }
        let area = quad.bounds.intersect(&quad.content_mask.bounds);
        let area = [
            area.left().0.ceil(),
            area.top().0.ceil(),
            area.right().0.floor(),
            area.bottom().0.floor(),
        ];
        if area[2] <= region[0]
            || area[3] <= region[1]
            || area[0] >= region[2]
            || area[1] >= region[3]
        {
            continue;
        }
        let mut rest = SmallVec::<[[f32; 4]; MAX_UNCOVERED]>::new();
        for part in &open {
            let [left, top, right, bottom] = *part;
            let covered = [
                left.max(area[0]),
                top.max(area[1]),
                right.min(area[2]),
                bottom.min(area[3]),
            ];
            if covered[0] >= covered[2] || covered[1] >= covered[3] {
                rest.push(*part);
                continue;
            }
            let around = [
                [left, top, right, covered[1]],
                [left, covered[3], right, bottom],
                [left, covered[1], covered[0], covered[3]],
                [covered[2], covered[1], right, covered[3]],
            ];
            rest.extend(
                around
                    .into_iter()
                    .filter(|[left, top, right, bottom]| left < right && top < bottom),
            );
        }
        if rest.len() <= MAX_UNCOVERED {
            open = rest;
        }
    }
    open.into_iter()
        .map(|[left, top, right, bottom]| {
            (
                left as u32,
                top as u32,
                (right - left) as u32,
                (bottom - top) as u32,
            )
        })
        .collect()
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::super::{HeadlessRenderTarget, WgpuHeadlessRenderer};
    use super::*;
    use anyhow::Context as _;
    use gpui::{
        AtlasKey, AtlasTile, BgraImage, ChangingScene, ContentMask, Hsla, ImageId,
        PlatformAtlas as _, PlatformHeadlessRenderer as _, PolychromeSprite, Primitive, Quad,
        RenderImageParams, ScaledPixels, point, size,
    };

    fn device_size(width: i32, height: i32) -> Size<DevicePixels> {
        size(DevicePixels(width), DevicePixels(height))
    }

    fn renderer(width: u32, height: u32) -> Result<WgpuHeadlessRenderer> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        resize_surface(&mut renderer, width, height);
        Ok(renderer)
    }

    /// Makes the renderer read from a texture that frames can be copied to, like the surface
    /// of a window.
    fn resize_surface(renderer: &mut WgpuHeadlessRenderer, width: u32, height: u32) {
        let texture = renderer
            .core
            .resources
            .device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("surface"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: renderer.core.target_format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        renderer.render_target = Some(HeadlessRenderTarget { texture, view });
    }

    fn insert_image(
        renderer: &WgpuHeadlessRenderer,
        id: usize,
        bgra: [u8; 4],
    ) -> Result<AtlasTile> {
        renderer
            .core
            .atlas
            .get_or_insert_with(image_key(id), &mut || {
                Ok(Some((device_size(16, 16), bgra.repeat(16 * 16).into())))
            })?
            .context("the atlas has no room for the image")
    }

    fn image_key(id: usize) -> AtlasKey {
        AtlasKey::Image(RenderImageParams {
            image_id: ImageId(id),
            frame_index: 0,
        })
    }

    fn redraw_changes(renderer: &mut WgpuHeadlessRenderer, scene: &Scene) -> Result<BgraImage> {
        let surface = renderer.render_target.as_ref().context("no surface")?;
        let surface = surface.texture.clone();
        let view = surface.create_view(&wgpu::TextureViewDescriptor::default());
        renderer
            .core
            .render_changes(scene, &surface, &view, wgpu::Color::BLACK)?;
        renderer.read_image()
    }

    /// Draws `scene` until a frame of it is kept.
    fn keep_frame(renderer: &mut WgpuHeadlessRenderer, scene: &Scene) -> Result<()> {
        for _ in 0..3 {
            assert!(renderer.core.kept_frame.is_none());
            redraw_changes(renderer, scene)?;
        }
        assert!(renderer.core.kept_frame.is_some());
        Ok(())
    }

    /// Redraws what changed, and returns the result next to a frame drawn from scratch.
    fn partial_and_full(
        renderer: &mut WgpuHeadlessRenderer,
        scene: &Scene,
    ) -> Result<(BgraImage, BgraImage)> {
        let surface = renderer.render_target.as_ref().context("no surface")?;
        let size = surface.size();
        let partial = redraw_changes(renderer, scene)?;
        Ok((partial, renderer.render_scene_to_image(scene, size)?))
    }

    fn bounds(x: f32, y: f32, width: f32, height: f32) -> Bounds<ScaledPixels> {
        Bounds {
            origin: point(x.into(), y.into()),
            size: size(width.into(), height.into()),
        }
    }

    fn quad(bounds: Bounds<ScaledPixels>, color: Hsla) -> Primitive {
        Primitive::from(Quad {
            bounds,
            content_mask: ContentMask { bounds },
            background: color.into(),
            ..Quad::default()
        })
    }

    fn scene(primitives: impl IntoIterator<Item = Primitive>) -> Scene {
        let mut scene = Scene::default();
        for primitive in primitives {
            scene.insert_primitive(primitive);
        }
        scene.finish();
        scene
    }

    #[test]
    fn redrawing_changes_matches_redrawing_everything() -> Result<()> {
        let mut renderer = renderer(128, 128)?;
        let tile = insert_image(&renderer, 1, [40, 90, 200, 255])?;
        let mut scenes = ChangingScene::new(0x5eed, tile);
        for frame in 0..200 {
            let (partial, full) = partial_and_full(&mut renderer, &scenes.next_frame())?;
            assert!(partial == full, "frame {frame} differs");
        }
        Ok(())
    }

    #[test]
    fn distant_changes_leave_the_gap_untouched() -> Result<()> {
        let mut renderer = renderer(640, 480)?;
        let make_scene = |offset: f32, middle| {
            scene([
                quad(bounds(0.0, 0.0, 640.0, 480.0), gpui::white()),
                quad(
                    bounds(8.0 + offset, 8.0, 24.0, 24.0),
                    gpui::red().opacity(0.6),
                ),
                quad(bounds(16.0, 12.0, 22.0, 22.0), gpui::blue().opacity(0.5)),
                quad(bounds(580.0 - offset, 440.0, 24.0, 24.0), gpui::blue()),
                quad(bounds(120.0, 180.0, 400.0, 120.0), middle),
            ])
        };
        keep_frame(&mut renderer, &make_scene(6.0, gpui::green()))?;
        // Mark the gap behind the renderer's back. Drawing it again would erase the mark.
        let marked = make_scene(6.0, gpui::red());
        let kept = renderer.core.kept_frame.take().context("no kept frame")?;
        renderer.core.render_frame(
            &marked,
            &kept.texture,
            &kept.view,
            device_size(640, 480),
            wgpu::Color::BLACK,
            None,
        )?;
        renderer.core.kept_frame = Some(kept);

        let partial = redraw_changes(&mut renderer, &make_scene(12.5, gpui::green()))?;
        let expected = make_scene(12.5, gpui::red());
        let expected = renderer.render_scene_to_image(&expected, device_size(640, 480))?;
        assert!(partial == expected);
        Ok(())
    }

    #[test]
    fn sprites_are_redrawn_when_their_atlas_tile_is_replaced() -> Result<()> {
        let mut renderer = renderer(64, 64)?;
        insert_image(&renderer, 1, [0, 0, 0, 255])?;
        let sprite = |tile, offset| {
            let bounds = bounds(offset, offset, 16.0, 16.0);
            Primitive::from(PolychromeSprite {
                order: 0,
                corner_curve: Default::default(),
                pad: 0,
                tile,
                grayscale: false.into(),
                opacity: 1.0,
                bounds,
                content_mask: ContentMask { bounds },
                corner_radii: Default::default(),
            })
        };

        let red = insert_image(&renderer, 2, [0, 0, 255, 255])?;
        let sprites = scene([sprite(red, 4.0), sprite(red, 44.0)]);
        keep_frame(&mut renderer, &sprites)?;
        let (before, _) = partial_and_full(&mut renderer, &sprites)?;
        renderer.core.atlas.remove(&image_key(2));
        let blue = insert_image(&renderer, 2, [255, 0, 0, 255])?;
        assert_eq!(red.bounds, blue.bounds, "the atlas should reuse the tile");
        let (partial, full) = partial_and_full(&mut renderer, &sprites)?;
        assert!(partial == full);
        assert!(partial != before);
        Ok(())
    }

    #[test]
    fn updating_a_grid_of_images_keeps_the_rest_of_the_frame() -> Result<()> {
        let mut renderer = renderer(640, 480)?;
        let background = quad(bounds(0., 0., 640., 480.), gpui::green());
        keep_frame(&mut renderer, &scene([background]))?;

        for page in 0..2 {
            let mut grid = Scene::default();
            grid.insert_primitive(quad(bounds(0., 0., 640., 480.), gpui::green()));
            for i in 0..100 {
                let tile = insert_image(
                    &renderer,
                    100 * page + i,
                    [i as u8, 0, (255 - page * 100) as u8, 255],
                )?;
                let bounds = bounds((i % 10 * 16) as f32, (i / 10 * 16) as f32, 16., 16.);
                grid.insert_primitive(PolychromeSprite {
                    order: 0,
                    corner_curve: Default::default(),
                    pad: 0,
                    tile,
                    grayscale: false.into(),
                    opacity: 1.0,
                    bounds,
                    content_mask: ContentMask { bounds },
                    corner_radii: Default::default(),
                });
            }
            grid.finish();
            let (partial, full) = partial_and_full(&mut renderer, &grid)?;
            assert!(partial == full);
            assert!(renderer.core.kept_frame.is_some());
        }
        Ok(())
    }

    #[test]
    fn frames_are_kept_while_little_changes() -> Result<()> {
        let mut renderer = renderer(64, 64)?;
        let make_scene = |background, dot| {
            scene([
                quad(bounds(0.0, 0.0, 64.0, 64.0), background),
                quad(bounds(8.0, 8.0, 8.0, 8.0), dot),
            ])
        };
        for (background, dot, kept) in [
            (gpui::red(), gpui::white(), false),
            (gpui::red(), gpui::black(), false),
            (gpui::red(), gpui::white(), true),
            (gpui::green(), gpui::white(), true),
            (gpui::green(), gpui::black(), true),
            (gpui::red(), gpui::black(), true),
            (gpui::green(), gpui::black(), false),
            (gpui::green(), gpui::white(), false),
            (gpui::red(), gpui::white(), false),
        ] {
            let (partial, full) = partial_and_full(&mut renderer, &make_scene(background, dot))?;
            assert!(partial == full);
            assert_eq!(renderer.core.kept_frame.is_some(), kept);
        }
        Ok(())
    }

    #[test]
    fn a_partial_redraw_clears_what_nothing_covers() -> Result<()> {
        let mut renderer = renderer(64, 64)?;
        let make_scene = |offset| {
            scene([
                quad(bounds(0.0, 0.0, 32.0, 64.0), gpui::white()),
                quad(bounds(offset, 24.0, 20.0, 16.0), gpui::red().opacity(0.5)),
            ])
        };
        keep_frame(&mut renderer, &make_scene(8.0))?;
        for offset in [20.0, 36.0, 30.5] {
            let (partial, full) = partial_and_full(&mut renderer, &make_scene(offset))?;
            assert!(partial == full, "offset {offset}");
        }
        Ok(())
    }

    #[test]
    fn a_removed_custom_pass_leaves_nothing_behind() -> Result<()> {
        const SOURCE: &str = "
            struct Uniforms { color: vec4<f32> }
            @group(0) @binding(0) var<uniform> uniforms: Uniforms;
            @vertex fn vertex(@builtin(vertex_index) id: u32) -> @builtin(position) vec4<f32> {
                let xy = vec2<f32>(f32((id << 1u) & 2u), f32(id & 2u));
                return vec4<f32>(xy * 2.0 - 1.0, 0.0, 1.0);
            }
            @fragment fn fragment() -> @location(0) vec4<f32> { return uniforms.color; }
        ";
        let mut renderer = renderer(64, 64)?;
        let background = || quad(bounds(0.0, 0.0, 64.0, 64.0), gpui::red());
        keep_frame(&mut renderer, &scene([background()]))?;
        let area = bounds(16.0, 16.0, 16.0, 16.0);
        let mut with_custom = Scene::default();
        with_custom.insert_primitive(background());
        renderer.paint_custom(
            &mut with_custom,
            gpui::CustomPass {
                bounds: area,
                content_mask: ContentMask { bounds: area },
                source: SOURCE,
                vertex: "vertex",
                fragment: "fragment",
                uniforms: &[0., 0., 1., 1.],
                vertices: &[],
                vertex_count: 3,
            },
            None,
        )?;
        with_custom.finish();
        let (partial, full) = partial_and_full(&mut renderer, &with_custom)?;
        assert!(partial == full);
        let (partial, full) = partial_and_full(&mut renderer, &scene([background()]))?;
        assert!(partial == full);
        Ok(())
    }

    #[test]
    fn only_opaque_rectangles_cover_a_region() {
        let rectangle = |x, y, width, height, color: Hsla| {
            let bounds = bounds(x, y, width, height);
            Quad {
                bounds,
                content_mask: ContentMask { bounds },
                background: color.into(),
                ..Quad::default()
            }
        };
        let open = |quads: &[Quad]| uncovered(quads, (10, 20, 100, 60)).into_vec();
        assert_eq!(open(&[]), [(10, 20, 100, 60)]);

        let sidebar = rectangle(0.0, 0.0, 40.0, 200.0, gpui::white());
        let chat = rectangle(40.0, 0.0, 160.0, 200.0, gpui::white());
        assert_eq!(open(&[sidebar, chat]), []);
        assert_eq!(open(&[sidebar]), [(40, 20, 70, 60)]);

        let glass = rectangle(40.0, 0.0, 160.0, 200.0, gpui::white().opacity(0.9));
        let rounded = Quad {
            corner_radii: Corners::all(ScaledPixels::from(4.0)),
            ..chat
        };
        let masked = Quad {
            content_mask: ContentMask {
                bounds: bounds(40.0, 0.0, 50.5, 200.0),
            },
            ..chat
        };
        assert_eq!(open(&[sidebar, glass, rounded]), [(40, 20, 70, 60)]);
        assert_eq!(open(&[sidebar, masked]), [(90, 20, 20, 60)]);

        let outside = [
            rectangle(0.0, 20.0, 10.75, 60.0, gpui::white()),
            rectangle(10.0, 0.0, 100.0, 20.75, gpui::white()),
            rectangle(109.25, 20.0, 40.0, 60.0, gpui::white()),
            rectangle(10.0, 79.25, 100.0, 20.0, gpui::white()),
        ];
        assert_eq!(open(&outside), [(10, 20, 100, 60)]);
        let crossing = rectangle(109.0, 20.0, 40.0, 60.0, gpui::white());
        assert_eq!(open(&[crossing]), [(10, 20, 99, 60)]);

        let hole = [
            rectangle(0.0, 0.0, 200.0, 40.5, gpui::white()),
            rectangle(0.0, 59.5, 200.0, 100.0, gpui::white()),
            rectangle(0.0, 40.0, 50.0, 20.0, gpui::white()),
            rectangle(70.0, 40.0, 50.0, 20.0, gpui::white()),
        ];
        assert_eq!(open(&hole), [(50, 40, 20, 20)]);
    }

    #[test]
    fn many_small_rectangles_do_not_shred_a_region() {
        let dots = (0..400)
            .map(|index| {
                let bounds = bounds((index % 20 * 10) as f32, (index / 20 * 10) as f32, 5.0, 5.0);
                Quad {
                    bounds,
                    content_mask: ContentMask { bounds },
                    background: gpui::white().into(),
                    ..Quad::default()
                }
            })
            .collect::<Vec<_>>();
        let open = uncovered(&dots, (0, 0, 200, 200));
        assert!(open.len() <= MAX_UNCOVERED);
        for dot_free in [(6, 6), (196, 196), (57, 143)] {
            let (x, y) = dot_free;
            assert!(open.iter().any(|&(left, top, width, height)| {
                (left..left + width).contains(&x) && (top..top + height).contains(&y)
            }));
        }
    }

    #[test]
    fn a_new_size_redraws_everything() -> Result<()> {
        let mut renderer = renderer(64, 64)?;
        let red = scene([quad(bounds(0.0, 0.0, 128.0, 128.0), gpui::red())]);
        keep_frame(&mut renderer, &red)?;
        resize_surface(&mut renderer, 128, 96);
        let (partial, full) = partial_and_full(&mut renderer, &red)?;
        assert!(partial == full);
        Ok(())
    }
}
