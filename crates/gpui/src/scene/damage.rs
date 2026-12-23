use std::{
    collections::VecDeque,
    hash::{Hash, Hasher},
};

use gpui_util::collections::{FxHashMap, FxHasher};
use smallvec::SmallVec;

use super::painted_frame::has_outside_content;
use crate::{
    AtlasChanges, AtlasTile, Bounds, ContentMask, DevicePixels, MonochromeSprite, PolychromeSprite,
    PrimitiveBatch, Quad, ScaledPixels, Scene, Shadow, SubpixelSprite, TransformationMatrix,
    Underline, point,
};

/// A rectangle of the render target, in whole device pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DamageRegion {
    /// The first damaged column.
    pub left: i32,
    /// The first damaged row.
    pub top: i32,
    /// The column after the last damaged one.
    pub right: i32,
    /// The row after the last damaged one.
    pub bottom: i32,
}

impl DamageRegion {
    /// The pixels a primitive can touch, with a pixel to spare for antialiased edges.
    fn painted(bounds: &Bounds<ScaledPixels>, mask: &ContentMask<ScaledPixels>) -> Self {
        let bounds = bounds.intersect(&mask.bounds);
        if bounds.is_empty() {
            return Self::default();
        }
        Self {
            left: bounds.left().as_f32().floor() as i32 - 1,
            top: bounds.top().as_f32().floor() as i32 - 1,
            right: (bounds.right().as_f32().ceil() as i32).saturating_add(1),
            bottom: (bounds.bottom().as_f32().ceil() as i32).saturating_add(1),
        }
    }

    /// Whether the region covers no pixels.
    pub fn is_empty(&self) -> bool {
        self.left >= self.right || self.top >= self.bottom
    }

    fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }

    /// The pixels in both regions, which is an empty region if there are none.
    pub fn intersect(self, other: Self) -> Self {
        Self {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        }
    }

    /// How many pixels a region covers that isn't empty and was clipped to the target.
    pub fn area(self) -> i64 {
        i64::from(self.right - self.left) * i64::from(self.bottom - self.top)
    }
}

impl From<DamageRegion> for Bounds<DevicePixels> {
    fn from(region: DamageRegion) -> Self {
        Self::from_corners(
            point(DevicePixels(region.left), DevicePixels(region.top)),
            point(DevicePixels(region.right), DevicePixels(region.bottom)),
        )
    }
}

/// Limits both the search per changed primitive and the number of rectangles drawn.
pub const MAX_DAMAGE_REGIONS: usize = 8;

/// The part of a frame to redraw.
#[derive(Clone, Debug, Default)]
pub struct Damage {
    /// The smallest rectangle that covers everything to redraw.
    pub bounds: DamageRegion,
    regions: [DamageRegion; MAX_DAMAGE_REGIONS],
    /// Zero means to use `bounds` alone, including after running out of slots.
    count: usize,
}

impl Damage {
    fn add(&mut self, region: DamageRegion) {
        if region.is_empty() {
            return;
        }
        let collapsed = self.count == 0 && !self.bounds.is_empty();
        self.bounds = self.bounds.union(region);
        if collapsed {
            return;
        }
        for prior in &mut self.regions[..self.count] {
            let joined = prior.union(region);
            if joined.area() <= prior.area() + region.area() {
                *prior = joined;
                return;
            }
        }
        if let Some(next) = self.regions.get_mut(self.count) {
            *next = region;
            self.count += 1;
        } else {
            self.count = 0;
        }
    }

    fn regions(&self) -> &[DamageRegion] {
        if self.count == 0 {
            std::slice::from_ref(&self.bounds)
        } else {
            &self.regions[..self.count]
        }
    }

    /// The regions, which may overlap, if drawing them alone saves at least half the pixels
    /// of `bounds`.
    pub fn sparse_regions(&self) -> Option<&[DamageRegion]> {
        let regions = self.regions();
        (regions.len() > 1
            && regions.iter().map(|r| r.area()).sum::<i64>() <= self.bounds.area() / 2)
            .then_some(regions)
    }

    /// The regions without overlaps, so that a renderer can draw them one after another
    /// without blending a pixel twice. Empty if there is nothing to redraw.
    pub fn separate_regions(&self) -> SmallVec<[DamageRegion; MAX_DAMAGE_REGIONS]> {
        let mut separate = SmallVec::<[DamageRegion; MAX_DAMAGE_REGIONS]>::new();
        for &region in self.regions() {
            let mut region = region;
            // A joined region can reach one that was checked before.
            while let Some(at) = separate
                .iter()
                .position(|other| !region.intersect(*other).is_empty())
            {
                region = region.union(separate.swap_remove(at));
            }
            if !region.is_empty() {
                separate.push(region);
            }
        }
        separate
    }
}

/// What every pixel of a frame depends on besides its scene.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameTarget {
    /// The width in device pixels.
    pub width: u32,
    /// The height in device pixels.
    pub height: u32,
    /// The color under the scene.
    pub clear_color: [f32; 4],
}

/// A primitive as it was painted, identified by everything but its draw order.
#[derive(Clone, Copy, Debug)]
struct Painted {
    key: u64,
    region: DamageRegion,
}

/// Finds the part of the render target that differs from what it already holds.
///
/// Meant for renderers that draw on the processor. With a GPU, finding the changes takes more
/// processor time than it saves.
#[derive(Default)]
pub struct FrameDamage {
    target: Option<FrameTarget>,
    painted: Vec<Painted>,
    /// What changed in each of the latest frames, one per buffer of the swap chain.
    /// The buffer about to be drawn into was last drawn that many frames ago.
    recent: VecDeque<Damage>,
}

impl FrameDamage {
    /// Makes the next frames redraw everything, because the buffers' contents are unknown.
    pub fn reset(&mut self) {
        self.target = None;
        self.painted = Vec::new();
    }

    /// Records `scene` as the next frame and returns the regions to redraw in a buffer
    /// that was last drawn `buffer_count` frames ago.
    ///
    /// What custom passes, surfaces and native views show isn't part of the scene. A frame
    /// with them is redrawn in full, and so is the one after it.
    pub fn advance(
        &mut self,
        scene: &Scene,
        atlas: &AtlasChanges,
        target: FrameTarget,
        buffer_count: usize,
    ) -> Damage {
        let whole = DamageRegion {
            left: 0,
            top: 0,
            right: target.width as i32,
            bottom: target.height as i32,
        };
        let has_outside_content = has_outside_content(scene);
        let painted = if has_outside_content {
            Vec::new()
        } else {
            painted_in_order(scene, &self.painted)
        };
        if has_outside_content || self.target != Some(target) {
            self.target = (!has_outside_content).then_some(target);
            self.recent.clear();
            self.recent.resize(
                buffer_count,
                Damage {
                    bounds: whole,
                    ..Damage::default()
                },
            );
        } else {
            let mut changed = Damage::default();
            match atlas {
                AtlasChanges::Tiles(_) => {
                    let mut add = |region: DamageRegion| changed.add(region.intersect(whole));
                    changed_primitives(&self.painted, &painted, &mut add);
                    repainted_tiles(scene, atlas, add);
                }
                AtlasChanges::Everything => changed.add(whole),
            }
            self.recent.push_back(changed);
            while self.recent.len() > buffer_count {
                self.recent.pop_front();
            }
        }
        self.painted = painted;
        let mut redraw = Damage::default();
        for frame in &self.recent {
            for &region in frame.regions() {
                redraw.add(region);
            }
        }
        redraw
    }
}

fn painted_in_order(scene: &Scene, previous: &[Painted]) -> Vec<Painted> {
    let mut painted = Vec::with_capacity(scene.len());
    for batch in scene.batches() {
        let mut push_sprite =
            |key,
             bounds: &Bounds<ScaledPixels>,
             mask: &ContentMask<ScaledPixels>,
             transformation: &TransformationMatrix| {
                let region = match previous.get(painted.len()) {
                    Some(last) if last.key == key => last.region,
                    _ => sprite_region(bounds, mask, transformation),
                };
                painted.push(Painted { key, region });
            };
        match batch {
            PrimitiveBatch::Shadows(range) => {
                painted.extend(scene.shadows[range].iter().map(|shadow| Painted {
                    key: key(
                        0,
                        &Shadow {
                            order: 0,
                            ..*shadow
                        },
                    ),
                    region: DamageRegion::painted(&shadow.bounds, &shadow.content_mask),
                }))
            }
            PrimitiveBatch::Quads(range) => {
                painted.extend(scene.quads[range].iter().map(|quad| Painted {
                    key: key(1, &Quad { order: 0, ..*quad }),
                    region: DamageRegion::painted(&quad.bounds, &quad.content_mask),
                }))
            }
            PrimitiveBatch::Paths(range) => {
                painted.extend(scene.paths[range].iter().map(|path| Painted {
                    // При общей геометрии у каждой отрисовки свои цвет, маска и правило заливки.
                    key: key(2, &(&path.paint, path.tiles.geometry_key())),
                    region: DamageRegion::painted(&path.bounds(), path.content_mask()),
                }))
            }
            PrimitiveBatch::Underlines(range) => {
                painted.extend(scene.underlines[range].iter().map(|underline| Painted {
                    key: key(
                        3,
                        &Underline {
                            order: 0,
                            ..*underline
                        },
                    ),
                    region: DamageRegion::painted(&underline.bounds, &underline.content_mask),
                }))
            }
            PrimitiveBatch::MonochromeSprites { range, .. } => {
                for sprite in &scene.monochrome_sprites[range] {
                    let key = key(
                        4,
                        &MonochromeSprite {
                            order: 0,
                            ..*sprite
                        },
                    );
                    push_sprite(
                        key,
                        &sprite.bounds,
                        &sprite.content_mask,
                        &sprite.transformation,
                    );
                }
            }
            PrimitiveBatch::SubpixelSprites { range, .. } => {
                for sprite in &scene.subpixel_sprites[range] {
                    let key = key(
                        5,
                        &SubpixelSprite {
                            order: 0,
                            ..*sprite
                        },
                    );
                    push_sprite(
                        key,
                        &sprite.bounds,
                        &sprite.content_mask,
                        &sprite.transformation,
                    );
                }
            }
            PrimitiveBatch::PolychromeSprites { range, .. } => {
                for sprite in &scene.polychrome_sprites[range] {
                    let key = key(
                        6,
                        &PolychromeSprite {
                            order: 0,
                            ..*sprite
                        },
                    );
                    push_sprite(
                        key,
                        &sprite.bounds,
                        &sprite.content_mask,
                        &TransformationMatrix::unit(),
                    );
                }
            }
            // Their content can change while the scene stays the same.
            PrimitiveBatch::Customs(_)
            | PrimitiveBatch::Surfaces(_)
            | PrimitiveBatch::NativeViews(_) => {}
        }
    }
    painted
}

/// A transformed sprite can land anywhere in its mask.
fn sprite_region(
    bounds: &Bounds<ScaledPixels>,
    mask: &ContentMask<ScaledPixels>,
    transformation: &TransformationMatrix,
) -> DamageRegion {
    if transformation.is_unit() {
        DamageRegion::painted(bounds, mask)
    } else {
        DamageRegion::painted(&mask.bounds, mask)
    }
}

fn key(seed: u64, primitive: &impl Hash) -> u64 {
    let mut hasher = FxHasher::default();
    seed.hash(&mut hasher);
    primitive.hash(&mut hasher);
    hasher.finish()
}

/// Covers every primitive that was added, removed or moved in the drawing order.
///
/// Outside these regions, both frames paint the same primitives in the same order.
fn changed_primitives(before: &[Painted], after: &[Painted], mut add: impl FnMut(DamageRegion)) {
    let same = |(before, after): &(&Painted, &Painted)| before.key == after.key;
    let prefix = before.iter().zip(after).take_while(same).count();
    let (before, after) = (&before[prefix..], &after[prefix..]);
    if before.is_empty() && after.is_empty() {
        return;
    }
    let suffix = before
        .iter()
        .rev()
        .zip(after.iter().rev())
        .take_while(same)
        .count();
    let (before, after) = (
        &before[..before.len() - suffix],
        &after[..after.len() - suffix],
    );

    // После отсечения одинаковых краёв два одиночных элемента заведомо различаются.
    if before.is_empty() || after.is_empty() || (before.len() == 1 && after.len() == 1) {
        for painted in before.iter().chain(after) {
            add(painted.region);
        }
        return;
    }

    let pairs = matches(before, after);
    let kept = if pairs.is_sorted_by_key(|&(old, _)| old) {
        pairs
    } else {
        longest_increasing(&pairs)
    };
    let (mut kept_before, mut kept_after) = (vec![false; before.len()], vec![false; after.len()]);
    for (before, after) in kept {
        kept_before[before] = true;
        kept_after[after] = true;
    }
    for (painted, kept) in before
        .iter()
        .zip(kept_before)
        .chain(after.iter().zip(kept_after))
    {
        if !kept {
            add(painted.region);
        }
    }
}

/// Pairs equal primitives by their indices, ordered by the index in `after`.
fn matches(before: &[Painted], after: &[Painted]) -> Vec<(usize, usize)> {
    // Одинаковые ключи сопоставляем в порядке рисования. Обход с конца
    // оставляет в таблице первое вхождение, остальные образуют цепочку.
    let mut first = FxHashMap::with_capacity_and_hasher(before.len(), Default::default());
    let mut next = Vec::new();
    let end = before.len();
    for (index, item) in before.iter().enumerate().rev() {
        if let Some(later) = first.insert(item.key, index) {
            // Ссылки нужны только для повторов. Все следующие индексы меньше.
            if next.is_empty() {
                next.resize(index + 1, end);
            }
            next[index] = later;
        }
    }

    let mut pairs = Vec::new();
    for (new_index, item) in after.iter().enumerate() {
        if let Some(old_index) = first.get_mut(&item.key)
            && *old_index != end
        {
            pairs.push((*old_index, new_index));
            *old_index = next.get(*old_index).copied().unwrap_or(end);
        }
    }
    pairs
}

/// The longest subsequence of `pairs` whose first indices increase.
fn longest_increasing(pairs: &[(usize, usize)]) -> Vec<(usize, usize)> {
    // `tails[n]` is the pair that ends the best subsequence of `n + 1` pairs so far.
    let mut tails: Vec<usize> = Vec::new();
    let mut previous = vec![None; pairs.len()];
    for (index, pair) in pairs.iter().enumerate() {
        let length = tails.partition_point(|&tail| pairs[tail].0 < pair.0);
        previous[index] = length.checked_sub(1).map(|length| tails[length]);
        if length == tails.len() {
            tails.push(index);
        } else {
            tails[length] = index;
        }
    }
    let mut next = tails.last().copied();
    let mut longest = Vec::with_capacity(tails.len());
    while let Some(index) = next {
        longest.push(pairs[index]);
        next = previous[index];
    }
    longest
}

/// Covers the sprites whose pixels in the atlas were replaced since the last frame.
fn repainted_tiles(scene: &Scene, atlas: &AtlasChanges, damage: impl FnMut(DamageRegion)) {
    if atlas.is_empty() {
        return;
    }
    let count = scene.monochrome_sprites.len()
        + scene.subpixel_sprites.len()
        + scene.polychrome_sprites.len();
    if let Some(touches) = atlas.tile_filter(count) {
        visit_repainted_tiles(scene, touches, damage);
    } else {
        visit_repainted_tiles(scene, |tile| atlas.touches(tile), damage);
    }
}

fn visit_repainted_tiles(
    scene: &Scene,
    touches: impl Fn(&AtlasTile) -> bool,
    mut damage: impl FnMut(DamageRegion),
) {
    for sprite in &scene.monochrome_sprites {
        if touches(&sprite.tile) {
            damage(sprite_region(
                &sprite.bounds,
                &sprite.content_mask,
                &sprite.transformation,
            ));
        }
    }
    for sprite in &scene.subpixel_sprites {
        if touches(&sprite.tile) {
            damage(sprite_region(
                &sprite.bounds,
                &sprite.content_mask,
                &sprite.transformation,
            ));
        }
    }
    for sprite in &scene.polychrome_sprites {
        if touches(&sprite.tile) {
            damage(DamageRegion::painted(&sprite.bounds, &sprite.content_mask));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PaintCustom;
    use std::rc::Rc;

    const TARGET: FrameTarget = FrameTarget {
        width: 100,
        height: 100,
        clear_color: [0.0; 4],
    };

    #[test]
    fn tile_filter_matches_individual_queries() {
        use crate::{AtlasTextureId, AtlasTextureKind, TileId, size};

        let texture = AtlasTextureId {
            kind: AtlasTextureKind::Monochrome,
            index: 0,
        };
        let other = AtlasTextureId {
            kind: AtlasTextureKind::Subpixel,
            index: 0,
        };
        let bounds = |x, y, width| {
            Bounds::new(
                point(DevicePixels(x), DevicePixels(y)),
                size(DevicePixels(width), DevicePixels(8)),
            )
        };
        let mut changes = AtlasChanges::default();
        // Фрагменты внутри широкой записи не должны скрыть её правый край.
        changes.add(texture, bounds(10, 0, 80));
        for x in (1..=15).rev() {
            changes.add(other, bounds(4 * x, 12, 3));
        }
        let check = |changes: &AtlasChanges| {
            let touches = changes.tile_filter(512).expect("индекс записей атласа");
            for texture_id in [texture, other] {
                for x in 0..=96 {
                    for y in [0, 8, 12, 20, 32, 63, 64, 72] {
                        let tile = AtlasTile {
                            texture_id,
                            tile_id: TileId(0),
                            padding: 0,
                            bounds: bounds(x, y, 2),
                        };
                        assert_eq!(touches(&tile), changes.touches(&tile), "{tile:?}");
                    }
                }
            }
        };
        check(&changes);
        let mut column = AtlasChanges::default();
        for y in (1..=8).rev() {
            column.add(texture, bounds(12, y * 8, 4));
        }
        check(&column);
        assert!(changes.tile_filter(1).is_none());
        changes.add_texture(other);
        assert!(changes.tile_filter(512).is_none());
    }

    #[test]
    fn path_damage_tracks_paint_and_geometry_with_equal_bounds() {
        use crate::{PaintedPath, PathBuilder, black, px, size, white};

        let triangle = |tip| {
            let mut builder = PathBuilder::fill();
            builder.move_to(point(px(10.), px(10.)));
            builder.line_to(point(px(70.), px(10.)));
            builder.line_to(point(px(tip), px(70.)));
            builder.close();
            builder.build().expect("замкнутый треугольник")
        };
        let mask = |width| ContentMask {
            bounds: Bounds {
                origin: point(px(0.), px(0.)),
                size: size(px(width), px(100.)),
            },
        };
        let path = triangle(20.);
        let first = PaintedPath::new(path.clone(), 1., mask(100.), black().into());
        let equal = PaintedPath::new(triangle(20.), 1., mask(100.), black().into());
        let recolored = PaintedPath::new(path.clone(), 1., mask(100.), white().into());
        let resized = PaintedPath::new(path, 1., mask(90.), white().into());
        let reshaped = PaintedPath::new(triangle(60.), 1., mask(90.), white().into());
        assert!(std::sync::Arc::ptr_eq(&first.tiles, &resized.tiles));
        assert_eq!(resized.bounds(), reshaped.bounds());

        let mut history = FrameDamage::default();
        let mut changed = |path| {
            let mut scene = Scene::default();
            scene.insert_primitive(path);
            scene.finish();
            !history
                .advance(&scene, &AtlasChanges::default(), TARGET, 1)
                .separate_regions()
                .is_empty()
        };
        assert!(changed(first.clone()));
        assert_eq!(first, equal);
        assert!(!changed(equal));
        assert!(changed(recolored));
        assert!(changed(resized));
        assert!(changed(reshaped.clone()));
        assert!(!changed(reshaped));
    }

    fn quad(x: f32, y: f32) -> Quad {
        let bounds = Bounds {
            origin: crate::point(x.into(), y.into()),
            size: crate::size(10.0.into(), 10.0.into()),
        };
        Quad {
            bounds,
            content_mask: ContentMask { bounds },
            ..Quad::default()
        }
    }

    fn region(left: i32, top: i32, right: i32, bottom: i32) -> DamageRegion {
        DamageRegion {
            left,
            top,
            right,
            bottom,
        }
    }

    fn advance(
        damage: &mut FrameDamage,
        quads: &[Quad],
        target: FrameTarget,
        buffer_count: usize,
    ) -> DamageRegion {
        redraw(damage, quads, target, buffer_count).bounds
    }

    fn redraw(
        damage: &mut FrameDamage,
        quads: &[Quad],
        target: FrameTarget,
        buffer_count: usize,
    ) -> Damage {
        let mut scene = Scene::default();
        for quad in quads {
            scene.insert_primitive(*quad);
        }
        scene.finish();
        damage.advance(&scene, &AtlasChanges::default(), target, buffer_count)
    }

    #[test]
    fn changing_a_glyph_replaces_the_previous_region_even_at_the_same_index() {
        use crate::{AtlasTextureId, AtlasTextureKind, TileId, size};

        let glyph = |index, cell, x| {
            let bounds = quad(x, 10.).bounds;
            MonochromeSprite {
                order: 0,
                animation: Default::default(),
                tile: AtlasTile {
                    texture_id: AtlasTextureId {
                        index,
                        kind: AtlasTextureKind::Monochrome,
                    },
                    tile_id: TileId(cell),
                    bounds: Bounds::new(
                        point(DevicePixels(cell as i32 * 16), DevicePixels(0)),
                        size(DevicePixels(16), DevicePixels(16)),
                    ),
                    padding: 0,
                },
                bounds,
                content_mask: ContentMask { bounds },
                color: crate::black(),
                transformation: TransformationMatrix::unit(),
            }
        };
        let mut changed = glyph(1, 1, 40.);
        changed.content_mask.bounds = Bounds::new(
            point(ScaledPixels(36.), ScaledPixels(4.)),
            size(ScaledPixels(24.), ScaledPixels(32.)),
        );
        changed.transformation =
            TransformationMatrix::unit().translate(point(ScaledPixels(2.), ScaledPixels(0.)));
        let frame = |sprite: MonochromeSprite| {
            let mut scene = Scene::default();
            for entry in [glyph(0, 0, 2.), sprite, glyph(1, 2, 70.)] {
                scene.insert_primitive(entry);
            }
            scene.finish();
            scene
        };
        let original = frame(glyph(1, 1, 20.));
        let shifted = frame(changed);
        let mut history = FrameDamage::default();
        let mut writes = AtlasChanges::default();
        history.advance(&original, &writes, TARGET, 1);
        assert!(
            history
                .advance(&original, &writes, TARGET, 1)
                .bounds
                .is_empty()
        );
        assert_eq!(
            history.advance(&shifted, &writes, TARGET, 1).bounds,
            region(19, 3, 61, 37)
        );
        assert!(
            history
                .advance(&shifted, &writes, TARGET, 1)
                .bounds
                .is_empty()
        );
        writes.add(changed.tile.texture_id, changed.tile.bounds);
        assert_eq!(
            history.advance(&shifted, &writes, TARGET, 1).bounds,
            region(35, 3, 61, 37)
        );
        assert_eq!(
            history
                .advance(&original, &AtlasChanges::default(), TARGET, 1)
                .bounds,
            region(19, 3, 61, 37)
        );
    }

    #[test]
    fn equal_primitives_are_paired_in_paint_order() {
        let painted = |key| Painted {
            key,
            region: DamageRegion::default(),
        };
        let before = [7, 9, 7, 7, 4, 9, 1].map(painted);
        let after = [9, 7, 9, 9, 1, 7, 1, 4].map(painted);
        assert_eq!(
            matches(&before, &after),
            [(1, 0), (0, 1), (5, 2), (6, 4), (2, 5), (4, 7)]
        );
    }

    #[test]
    fn damage_covers_where_a_primitive_was_and_is() {
        let mut damage = FrameDamage::default();
        let still = quad(80.0, 80.0);
        advance(&mut damage, &[quad(10.0, 10.0), still], TARGET, 1);
        assert_eq!(
            advance(&mut damage, &[quad(30.0, 10.0), still], TARGET, 1),
            region(9, 9, 41, 21)
        );
        assert!(advance(&mut damage, &[quad(30.0, 10.0), still], TARGET, 1).is_empty());
    }

    #[test]
    fn distant_changes_expire_separately_for_each_buffer() {
        let mut damage = FrameDamage::default();
        let first = quad(-4.5, 0.0);
        let second = quad(95.0, 90.0);
        for _ in 0..3 {
            advance(&mut damage, &[], TARGET, 3);
        }
        advance(&mut damage, &[first], TARGET, 3);
        for _ in 0..2 {
            let changes = redraw(&mut damage, &[first, second], TARGET, 3);
            assert_eq!(
                changes.sparse_regions().unwrap(),
                &[region(0, 0, 7, 11), region(94, 89, 100, 100)]
            );
        }
        assert_eq!(
            advance(&mut damage, &[first, second], TARGET, 3),
            region(94, 89, 100, 100)
        );
        assert!(advance(&mut damage, &[first, second], TARGET, 3).is_empty());
    }

    #[test]
    fn dense_and_fragmented_changes_use_one_bounding_rectangle() {
        let mut damage = FrameDamage::default();
        advance(&mut damage, &[], TARGET, 1);
        let dense = redraw(&mut damage, &[quad(1.0, 0.0), quad(15.0, 0.0)], TARGET, 1);
        assert_eq!(dense.bounds, region(0, 0, 26, 11));
        assert!(dense.sparse_regions().is_none());

        let scattered = (0..16)
            .map(|i| quad((i % 4) as f32 * 30.0, (i / 4) as f32 * 30.0))
            .collect::<Vec<_>>();
        let fragmented = redraw(&mut damage, &scattered, TARGET, 1);
        assert_eq!(fragmented.bounds, region(0, 0, 100, 100));
        assert!(fragmented.sparse_regions().is_none());
    }

    #[test]
    fn separate_regions_cover_every_region_without_overlaps() {
        let mut damage = Damage::default();
        assert!(damage.separate_regions().is_empty());
        for region in [
            region(0, 0, 30, 10),
            region(60, 60, 70, 70),
            region(20, 0, 30, 40),
            region(0, 35, 25, 45),
        ] {
            damage.add(region);
        }
        assert_eq!(
            damage.separate_regions().as_slice(),
            &[region(60, 60, 70, 70), region(0, 0, 30, 45)]
        );
    }

    #[test]
    fn each_buffer_gets_the_changes_of_the_frames_it_missed() {
        let mut damage = FrameDamage::default();
        let whole = region(0, 0, 100, 100);
        for _ in 0..3 {
            assert_eq!(advance(&mut damage, &[], TARGET, 3), whole);
        }
        assert!(advance(&mut damage, &[], TARGET, 3).is_empty());
        for _ in 0..3 {
            assert_eq!(
                advance(&mut damage, &[quad(10.0, 10.0)], TARGET, 3),
                region(9, 9, 21, 21)
            );
        }
        assert!(advance(&mut damage, &[quad(10.0, 10.0)], TARGET, 3).is_empty());
    }

    #[test]
    fn another_target_or_a_reset_redraws_everything() {
        let mut damage = FrameDamage::default();
        let whole = region(0, 0, 100, 100);
        advance(&mut damage, &[], TARGET, 1);
        let clear_color = [1.0; 4];
        let target = FrameTarget {
            clear_color,
            ..TARGET
        };
        let quads = [quad(5.0, 10.0)];
        assert_eq!(advance(&mut damage, &quads, target, 1), whole);
        assert!(advance(&mut damage, &quads, target, 1).is_empty());
        assert_eq!(damage.painted.len(), 1);
        damage.reset();
        assert_eq!(damage.painted.capacity(), 0);
        assert_eq!(advance(&mut damage, &quads, target, 1), whole);
    }

    #[test]
    fn outside_content_redraws_its_frame_and_the_next_one() {
        let whole = region(0, 0, 100, 100);
        let mut with_custom = Scene::default();
        with_custom.insert_primitive(PaintCustom {
            order: 0,
            bounds: quad(10.0, 10.0).bounds,
            content_mask: quad(10.0, 10.0).content_mask,
            reads_target: false,
            data: Rc::new(()),
        });
        with_custom.finish();
        let mut damage = FrameDamage::default();
        advance(&mut damage, &[], TARGET, 1);
        assert!(advance(&mut damage, &[], TARGET, 1).is_empty());
        for _ in 0..2 {
            let changes = damage.advance(&with_custom, &AtlasChanges::default(), TARGET, 1);
            assert_eq!(changes.bounds, whole);
        }
        assert_eq!(advance(&mut damage, &[], TARGET, 1), whole);
        assert!(advance(&mut damage, &[], TARGET, 1).is_empty());
    }

    #[test]
    fn a_backdrop_effect_discards_the_snapshot_until_regular_frames_resume() {
        let tile = quad(10.0, 10.0);
        let mut mixed = Scene::default();
        mixed.insert_primitive(tile);
        mixed.insert_primitive(PaintCustom::backdrop_effect(
            Rc::new(crate::BackdropEffect {
                bounds: tile.bounds,
                textures: Vec::new(),
                steps: Vec::new(),
            }),
            tile.content_mask,
        ));
        mixed.finish();

        let whole = region(0, 0, 100, 100);
        for buffers in [0, 1, 3] {
            let mut damage = FrameDamage::default();
            advance(&mut damage, &[tile], TARGET, buffers);
            let expected = if buffers == 0 {
                DamageRegion::default()
            } else {
                whole
            };
            for _ in 0..2 {
                let changes = damage.advance(&mixed, &AtlasChanges::default(), TARGET, buffers);
                assert_eq!(changes.bounds, expected);
                assert_eq!(damage.painted.capacity(), 0);
            }
            for _ in 0..buffers {
                assert_eq!(advance(&mut damage, &[tile], TARGET, buffers), whole);
            }
            assert!(advance(&mut damage, &[tile], TARGET, buffers).is_empty());
        }
    }

    #[test]
    fn only_primitives_that_changed_places_are_damaged() {
        let painted = |key| Painted {
            key,
            region: region(key as i32, 0, key as i32 + 1, 1),
        };
        let order = |keys: &[u64]| keys.iter().copied().map(painted).collect::<Vec<_>>();
        let changed = |before: &[u64], after: &[u64]| {
            let mut damage = Damage::default();
            changed_primitives(&order(before), &order(after), |rect| damage.add(rect));
            damage.bounds
        };
        assert_eq!(
            changed(&[1, 2, 3, 4, 5], &[1, 5, 2, 3, 4]),
            region(5, 0, 6, 1)
        );
        assert_eq!(changed(&[1, 2, 3, 4], &[1, 3, 4]), region(2, 0, 3, 1));
        assert_eq!(changed(&[7, 7, 1], &[7, 1]), region(7, 0, 8, 1));
        assert!(changed(&[1, 2, 2, 3], &[1, 2, 2, 3]).is_empty());
    }
}
