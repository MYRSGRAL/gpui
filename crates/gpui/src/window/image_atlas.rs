use super::frame_records::FrameRecords;
use crate::{
    AtlasKey, AtlasTextureId, AtlasTextureKind, AtlasTile, DevicePixels, ImageId, ParsedSvg,
    PlatformAtlas, RenderImage, RenderImageParams, Size, Window, scene::BufferRetention,
};
use anyhow::Result;
use gpui_util::{
    ResultExt,
    collections::{FxHashMap, FxHashSet},
};
use std::{
    borrow::Cow,
    collections::hash_map::Entry,
    sync::{Arc, Weak},
};

pub(super) const MAX_INACTIVE_IMAGE_ATLAS_BYTES: usize = 64 * 1024 * 1024;

/// Unused glyphs and SVGs stay in the atlas until at least this many bytes are added.
pub(super) const MIN_SPRITE_EVICTION_BYTES: usize = 2 * 1024 * 1024;

/// A few short-circuiting searches cost less than marking every paint in a frame.
const SMALL_DROP_LIMIT: usize = 8;

/// Identifies an image tile in [`WindowImageAtlasCache`].
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ImageTileKey {
    Frame(RenderImageParams),
    Svg(SvgRasterKey),
}

impl ImageTileKey {
    #[cfg(test)]
    pub(super) fn frame_id(self) -> (ImageId, usize) {
        match self {
            Self::Frame(params) => (params.image_id, params.frame_index),
            Self::Svg(key) => (key.image_id, 0),
        }
    }

    fn image_id(self) -> ImageId {
        match self {
            Self::Frame(params) => params.image_id,
            Self::Svg(key) => key.image_id,
        }
    }
}

/// An SVG image rasterized at the size it is painted at.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct SvgRasterKey {
    image_id: ImageId,
    size: Size<DevicePixels>,
}

struct ResidentImageTile {
    /// Where the tile is stored in the sprite atlas.
    params: RenderImageParams,
    texture_id: AtlasTextureId,
    bytes: usize,
    last_used_frame: u64,
    drop_requested: bool,
    pinned_for_reap: bool,
    animation_over_budget: bool,
}

#[derive(Default)]
struct InactiveTextureGroup {
    has_active: bool,
    has_inactive: bool,
    max_last_used_frame: u64,
    bytes: usize,
    eviction_index: Option<usize>,
}

struct ImageOwner {
    id: ImageId,
    image: Weak<RenderImage>,
    tiles: usize,
}

#[derive(Default)]
struct ImageOwners {
    indices: FxHashMap<ImageId, usize>,
    entries: Vec<ImageOwner>,
    checked_generation: usize,
    retention: BufferRetention,
}

impl ImageOwners {
    fn trim(&mut self) {
        // The index and the dense owner list always have the same number of entries.
        if let Some(target) = self.retention.shrink_target(
            self.entries.len(),
            self.entries.capacity(),
            size_of::<ImageOwner>() + size_of::<(ImageId, usize)>(),
        ) {
            self.entries.shrink_to(target);
            self.indices.shrink_to(target);
        }
    }

    fn add_tile(&mut self, data: &Arc<RenderImage>) {
        let index = self.indices.entry(data.id).or_insert_with(|| {
            let index = self.entries.len();
            self.entries.push(ImageOwner {
                id: data.id,
                image: Arc::downgrade(data),
                tiles: 0,
            });
            index
        });
        self.entries[*index].tiles += 1;
    }

    fn remove_tile(&mut self, key: ImageTileKey) {
        let id = key.image_id();
        let index = self.indices[&id];
        let owner = &mut self.entries[index];
        owner.tiles -= 1;
        if owner.tiles == 0 {
            self.indices.remove(&id);
            self.entries.swap_remove(index);
            if let Some(moved) = self.entries.get(index) {
                self.indices.insert(moved.id, index);
            }
        }
    }

    fn is_dropped(&self, key: ImageTileKey) -> bool {
        self.entries[self.indices[&key.image_id()]]
            .image
            .strong_count()
            == 0
    }

    fn has_expired_owner(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.image.strong_count() == 0)
    }

    fn count_dropped_tiles_until_batch(&mut self) -> usize {
        if self.entries.is_empty() {
            return 0;
        }
        let generation = RenderImage::drop_generation();
        if self.checked_generation == generation {
            return 0;
        }
        let mut dropped = 0;
        for owner in &self.entries {
            if owner.image.strong_count() == 0 {
                dropped += owner.tiles;
                if dropped > SMALL_DROP_LIMIT {
                    break;
                }
            }
        }
        // A paint record may still pin a dropped tile. Retry even without another drop.
        if dropped == 0 {
            self.checked_generation = generation;
        }
        dropped
    }
}

pub(super) struct WindowImageAtlasCache {
    frame_counter: u64,
    max_inactive_bytes: usize,
    resident_tiles: FxHashMap<ImageTileKey, ResidentImageTile>,
    tile_retention: BufferRetention,
    owners: ImageOwners,
}

impl WindowImageAtlasCache {
    pub(super) fn new(max_inactive_bytes: usize) -> Self {
        Self {
            frame_counter: 0,
            max_inactive_bytes,
            resident_tiles: FxHashMap::default(),
            tile_retention: BufferRetention::default(),
            owners: ImageOwners::default(),
        }
    }

    fn record_tile(
        &mut self,
        data: &Arc<RenderImage>,
        key: ImageTileKey,
        params: RenderImageParams,
        sprite_atlas: &dyn PlatformAtlas,
        tile: AtlasTile,
    ) {
        let size = tile.bounds.size;
        let tile_bytes = (size.width.0.max(0) as usize)
            .saturating_mul(size.height.0.max(0) as usize)
            .saturating_mul(4);
        let bytes = if size.width.0 > 512 || size.height.0 > 512 {
            sprite_atlas.texture_bytes(tile.texture_id).max(tile_bytes)
        } else {
            tile_bytes
        };
        let frame_count = data.frame_count();
        let entry = self.resident_tiles.entry(key);
        let drop_requested = match &entry {
            Entry::Occupied(entry) => entry.get().drop_requested,
            Entry::Vacant(_) => {
                self.owners.add_tile(data);
                false
            }
        };
        entry.insert_entry(ResidentImageTile {
            params,
            texture_id: tile.texture_id,
            bytes,
            last_used_frame: self.frame_counter,
            drop_requested,
            pinned_for_reap: false,
            animation_over_budget: frame_count > 1
                && bytes.saturating_mul(frame_count) > self.max_inactive_bytes,
        });
    }

    fn svg_tile(
        &mut self,
        key: SvgRasterKey,
        sprite_atlas: &dyn PlatformAtlas,
    ) -> Option<(ImageTileKey, RenderImageParams, AtlasTile)> {
        let key = ImageTileKey::Svg(key);
        let params = self.resident_tiles.get(&key)?.params;
        let tile = sprite_atlas
            .get_or_insert_with(AtlasKey::from(params), &mut || Ok(None))
            .log_err()
            .flatten();
        if tile.is_none() {
            self.remove_tile(key);
        }
        Some((key, params, tile?))
    }

    fn request_drop(
        &mut self,
        data: &RenderImage,
        sprite_atlas: &dyn PlatformAtlas,
        rendered_painted: &[ImageTileKey],
        records: &FrameRecords,
    ) {
        let probe_untracked_frames = data.svg.is_none()
            && (!rendered_painted.is_empty() || records.painted_image_keys().next().is_some())
            && !self.owners.indices.contains_key(&data.id);
        for frame_index in 0..data.frame_count() {
            let params = RenderImageParams {
                image_id: data.id,
                frame_index,
            };
            // Платформенный атлас может содержать плитку без записи о рисовании.
            if probe_untracked_frames
                && matches!(
                    sprite_atlas.get_or_insert_with(params.into(), &mut || Ok(None)),
                    Ok(None)
                )
            {
                continue;
            }
            let key = ImageTileKey::Frame(params);
            if rendered_painted.contains(&key) || records.contains_painted_image(key) {
                if let Some(tile) = self.resident_tiles.get_mut(&key) {
                    tile.drop_requested = true;
                }
            } else {
                self.remove_tile(key);
                sprite_atlas.remove(&AtlasKey::from(params));
            }
        }
        if data.svg.is_some() {
            self.retain_tiles(sprite_atlas, |key, tile, _| {
                if !matches!(key, ImageTileKey::Svg(key) if key.image_id == data.id) {
                    return true;
                }
                if rendered_painted.contains(key) || records.contains_painted_image(*key) {
                    tile.drop_requested = true;
                    return true;
                }
                false
            });
        }
    }

    pub(super) fn finish_frame(
        &mut self,
        sprite_atlas: &dyn PlatformAtlas,
        rendered_painted: &[ImageTileKey],
    ) {
        self.frame_counter = self.frame_counter.wrapping_add(1);
        if let Some(target) = self.tile_retention.shrink_target(
            self.resident_tiles.len(),
            self.resident_tiles.capacity(),
            size_of::<(ImageTileKey, ResidentImageTile)>(),
        ) {
            self.resident_tiles.shrink_to(target);
        }
        self.owners.trim();
        if self.resident_tiles.is_empty() {
            return;
        }
        let current_frame = self.frame_counter;

        let mut active_tiles = 0;
        for key in rendered_painted {
            if let Some(tile) = self.resident_tiles.get_mut(key)
                && tile.last_used_frame != current_frame
            {
                tile.last_used_frame = current_frame;
                active_tiles += 1;
            }
        }
        let inactive_tiles = self.resident_tiles.len() - active_tiles;
        if inactive_tiles == 0 {
            return;
        }

        let check_owners = inactive_tiles < active_tiles || self.owners.has_expired_owner();
        let mut texture_groups = FxHashMap::<AtlasTextureId, InactiveTextureGroup>::default();
        self.retain_tiles(sprite_atlas, |key, tile, owners| {
            let active = tile.last_used_frame == current_frame;
            if !active
                && (tile.drop_requested
                    || tile.animation_over_budget
                    || (check_owners && owners.is_dropped(*key)))
            {
                return false;
            }
            let group = texture_groups.entry(tile.texture_id).or_default();
            if active {
                group.has_active = true;
            } else {
                group.has_inactive = true;
                group.max_last_used_frame = group.max_last_used_frame.max(tile.last_used_frame);
                group.bytes = group.bytes.saturating_add(tile.bytes);
            }
            true
        });

        let mut total_inactive_bytes = 0usize;
        for (&texture_id, group) in &mut texture_groups {
            if !group.has_active {
                let bytes = sprite_atlas.texture_bytes(texture_id);
                if bytes != 0 {
                    group.bytes = bytes;
                }
            }
            total_inactive_bytes = total_inactive_bytes.saturating_add(group.bytes);
        }
        if total_inactive_bytes <= self.max_inactive_bytes {
            return;
        }

        let mut evictions = texture_groups
            .iter()
            .filter(|(_, group)| group.has_inactive)
            .map(|(&id, group)| (group.max_last_used_frame, id, Vec::new()))
            .collect::<Vec<_>>();
        evictions.sort_unstable_by_key(|(frame, _, _)| *frame);
        for (index, (_, id, _)) in evictions.iter().enumerate() {
            if total_inactive_bytes <= self.max_inactive_bytes {
                break;
            }
            let group = texture_groups.get_mut(id).expect("group from this frame");
            group.eviction_index = Some(index);
            total_inactive_bytes = total_inactive_bytes.saturating_sub(group.bytes);
        }
        for (&key, tile) in &self.resident_tiles {
            if tile.last_used_frame != current_frame
                && let Some(index) = texture_groups[&tile.texture_id].eviction_index
            {
                evictions[index].2.push(key);
            }
        }
        for key in evictions.into_iter().flat_map(|(_, _, keys)| keys) {
            if let Some(tile) = self.remove_tile(key) {
                sprite_atlas.remove(&AtlasKey::from(tile.params));
            }
        }
    }

    fn reap_dropped_images(
        &mut self,
        sprite_atlas: &dyn PlatformAtlas,
        rendered_painted: &[ImageTileKey],
        records: &FrameRecords,
    ) {
        let dropped = self.owners.count_dropped_tiles_until_batch();
        if dropped == 0 {
            return;
        }
        if dropped <= SMALL_DROP_LIMIT {
            self.retain_tiles(sprite_atlas, |key, _, owners| {
                !owners.is_dropped(*key)
                    || rendered_painted.contains(key)
                    || records.contains_painted_image(*key)
            });
            return;
        }
        // A whole grid can lose its last image references in one update.
        // Mark the tiles once instead of rescanning both lists for each owner.
        for key in rendered_painted.iter().chain(records.painted_image_keys()) {
            if let Some(tile) = self.resident_tiles.get_mut(key) {
                tile.pinned_for_reap = true;
            }
        }
        self.retain_tiles(sprite_atlas, |key, tile, owners| {
            std::mem::take(&mut tile.pinned_for_reap) || !owners.is_dropped(*key)
        });
    }

    fn remove_tile(&mut self, key: ImageTileKey) -> Option<ResidentImageTile> {
        let tile = self.resident_tiles.remove(&key)?;
        self.owners.remove_tile(key);
        Some(tile)
    }

    fn retain_tiles(
        &mut self,
        sprite_atlas: &dyn PlatformAtlas,
        mut keep: impl FnMut(&ImageTileKey, &mut ResidentImageTile, &ImageOwners) -> bool,
    ) {
        self.resident_tiles.retain(|key, tile| {
            if keep(key, tile, &self.owners) {
                return true;
            }
            self.owners.remove_tile(*key);
            sprite_atlas.remove(&AtlasKey::from(tile.params));
            false
        });
    }
}

/// Shrinks BGRA `pixels` so that neither side is longer than `max_dimension`.
///
/// Each output pixel is the average of the source pixels it covers. Straight-alpha pixels are weighted by their alpha.
fn shrink_to_fit(
    size: Size<DevicePixels>,
    pixels: &[u8],
    premultiplied: bool,
    max_dimension: DevicePixels,
) -> (Size<DevicePixels>, Cow<'_, [u8]>) {
    let longest = size.width.max(size.height);
    if longest <= max_dimension || max_dimension.0 <= 0 {
        return (size, Cow::Borrowed(pixels));
    }
    let shrunk = size.map(|side| {
        let side = i64::from(side.0) * i64::from(max_dimension.0) / i64::from(longest.0);
        DevicePixels(side.max(1) as i32)
    });
    let covered = |index: i32, source: DevicePixels, output: DevicePixels| {
        let edge =
            |index: i32| (i64::from(index) * i64::from(source.0) / i64::from(output.0)) as usize;
        edge(index)..edge(index + 1)
    };

    let row_len = size.width.0 as usize;
    let (pixels, _) = pixels.as_chunks::<4>();
    let mut output = Vec::with_capacity(shrunk.width.0 as usize * shrunk.height.0 as usize * 4);
    for y in 0..shrunk.height.0 {
        let rows = covered(y, size.height, shrunk.height);
        for x in 0..shrunk.width.0 {
            let columns = covered(x, size.width, shrunk.width);
            if rows.len() == 1 && columns.len() == 1 {
                let pixel = pixels[rows.start * row_len + columns.start];
                output.extend(if pixel[3] == 0 { [0; 4] } else { pixel });
                continue;
            }
            let mut color_sum = [0u64; 3];
            let mut alpha_sum = 0u64;
            for row in rows.clone() {
                let row = &pixels[row * row_len..][..row_len];
                for [blue, green, red, alpha] in &row[columns.clone()] {
                    let alpha = u64::from(*alpha);
                    alpha_sum += alpha;
                    let alpha = if premultiplied { 1 } else { alpha };
                    for (sum, channel) in color_sum.iter_mut().zip([blue, green, red]) {
                        *sum += u64::from(*channel) * alpha;
                    }
                }
            }
            let count = (rows.len() * columns.len()) as u64;
            let weight = if premultiplied {
                count
            } else {
                alpha_sum.max(1)
            };
            output.extend(color_sum.map(|sum| ((sum + weight / 2) / weight) as u8));
            output.push(((alpha_sum + count / 2) / count) as u8);
        }
    }
    (shrunk, Cow::Owned(output))
}

/// Multiplies straight-alpha BGRA colors by their alpha, borrowing unchanged images.
fn premultiply(pixels: Cow<'_, [u8]>) -> Cow<'_, [u8]> {
    const BLOCK_PIXELS: usize = 128;
    // Keep the opaque scan vectorized. Transparent black is also unchanged, but
    // a fully transparent pixel with hidden color still needs that color cleared.
    let Some(first) = pixels
        .as_chunks::<4>()
        .0
        .chunks(BLOCK_PIXELS)
        .position(|block| {
            block.iter().fold(u8::MAX, |alpha, pixel| alpha & pixel[3]) != u8::MAX
                && block
                    .iter()
                    .any(|pixel| pixel[3] != u8::MAX && *pixel != [0; 4])
        })
    else {
        return pixels;
    };
    let mut pixels = pixels.into_owned();
    for [color @ .., alpha] in &mut pixels.as_chunks_mut::<4>().0[first * BLOCK_PIXELS..] {
        for channel in color {
            *channel = ((u16::from(*channel) * u16::from(*alpha) + 127) / 255) as u8;
        }
    }
    Cow::Owned(pixels)
}

impl Window {
    /// The atlas tile to paint `image` from, in premultiplied BGRA.
    pub(super) fn image_tile_for_paint(
        &mut self,
        image: &Arc<RenderImage>,
        frame_index: usize,
        svg_size: Option<Size<DevicePixels>>,
    ) -> Result<Option<AtlasTile>> {
        let raster = svg_size.and_then(|size| self.svg_raster(image, size));
        let (key, params, tile) = match raster {
            Some(raster) => raster,
            None => {
                let params = RenderImageParams {
                    image_id: image.id,
                    frame_index,
                };
                let max_dimension = self.sprite_atlas.max_texture_dimension();
                let tile = self
                    .sprite_atlas
                    .get_or_insert_with(params.into(), &mut || {
                        let bytes = image
                            .as_bytes(frame_index)
                            .expect("It's the caller's job to pass a valid frame index");
                        let size = image.size(frame_index);
                        let premultiplied = image.is_premultiplied(frame_index);
                        let (size, bytes) =
                            shrink_to_fit(size, bytes, premultiplied, max_dimension);
                        let bytes = if premultiplied {
                            bytes
                        } else {
                            premultiply(bytes)
                        };
                        Ok(Some((size, bytes)))
                    })?;
                let Some(tile) = tile else {
                    return Ok(None);
                };
                (ImageTileKey::Frame(params), params, tile)
            }
        };
        if tile.bounds.is_empty() {
            return Ok(None);
        }
        self.rendered_frame.records.push_painted_image(key);
        self.image_atlas_cache
            .record_tile(image, key, params, self.sprite_atlas.as_ref(), tile);
        Ok(Some(tile))
    }

    fn svg_raster(
        &mut self,
        image: &Arc<RenderImage>,
        size: Size<DevicePixels>,
    ) -> Option<(ImageTileKey, RenderImageParams, AtlasTile)> {
        let sprite_atlas = self.sprite_atlas.as_ref();
        let cache = &mut self.image_atlas_cache;
        let key = SvgRasterKey {
            image_id: image.id,
            size: ParsedSvg::paint_raster_size(size, sprite_atlas.max_texture_dimension()),
        };
        if let Some(raster) = cache.svg_tile(key, sprite_atlas) {
            return Some(raster);
        }
        let svg = image.svg.as_ref()?;
        let (size, bytes) = svg.rasterize_for_paint(key.size).log_err()?;
        let params = RenderImageParams {
            image_id: ImageId::next(),
            frame_index: 0,
        };
        let tile = sprite_atlas
            .get_or_insert_with(AtlasKey::from(params), &mut || {
                Ok(Some((size, Cow::Borrowed(&bytes))))
            })
            .log_err()
            .flatten()?;
        Some((ImageTileKey::Svg(key), params, tile))
    }

    /// Evicts glyphs and SVGs that the current frame doesn't show, once enough were added since
    /// the last time. Text and icons that change size add new tiles for every size.
    pub(super) fn evict_unused_sprites(&mut self) {
        if self.glyph_cache.added_tile_bytes <= self.glyph_cache.max_added_tile_bytes {
            return;
        }
        // Views that are reused in later frames keep the tiles they were painted with,
        // and uncached root views stream sprites directly into the scene without a record.
        let mut painted = self.rendered_frame.records.painted_tiles();
        painted.extend(
            self.rendered_frame
                .scene
                .monochrome_sprites
                .iter()
                .map(|sprite| (sprite.tile.texture_id, sprite.tile.tile_id)),
        );
        painted.extend(
            self.rendered_frame
                .scene
                .subpixel_sprites
                .iter()
                .map(|sprite| (sprite.tile.texture_id, sprite.tile.tile_id)),
        );
        painted.extend(
            self.rendered_frame
                .scene
                .polychrome_sprites
                .iter()
                .map(|sprite| (sprite.tile.texture_id, sprite.tile.tile_id)),
        );
        let is_painted = |tile: AtlasTile| painted.contains(&(tile.texture_id, tile.tile_id));

        let mut unused = FxHashSet::default();
        self.sprite_atlas.remove_where(&mut |key| {
            if !matches!(key, AtlasKey::Image(_)) {
                unused.insert(key.clone());
            }
            false
        });
        let mut painted_bytes = 0;
        unused.retain(|key| {
            let tile = self
                .sprite_atlas
                .get_or_insert_with(key.clone(), &mut || Ok(None))
                .log_err()
                .flatten();
            let Some(tile) = tile.filter(|tile| is_painted(*tile)) else {
                return true;
            };
            let bytes_per_pixel = match key.texture_kind() {
                AtlasTextureKind::Monochrome => 1,
                AtlasTextureKind::Polychrome | AtlasTextureKind::Subpixel => 4,
            };
            let size = tile.bounds.size;
            painted_bytes += size.width.0 as usize * size.height.0 as usize * bytes_per_pixel;
            false
        });

        // The flag also reports a cleared atlas, whose tiles the glyph cache must forget.
        if self.sprite_atlas.take_glyphs_invalidated() {
            self.glyph_cache.clear();
        }
        self.sprite_atlas
            .remove_where(&mut |key| unused.contains(key));
        self.sprite_atlas.take_glyphs_invalidated();
        self.glyph_cache
            .entries
            .retain(|_, glyph| glyph.tile.is_some_and(is_painted));
        self.glyph_cache.invalidate_hot_cache();
        if self.glyph_cache.entries.capacity()
            > 1024.max(self.glyph_cache.entries.len().saturating_mul(4))
        {
            self.glyph_cache.entries.shrink_to_fit();
        }
        self.glyph_cache.added_tile_bytes = 0;
        // Allow for as much as is in use, so that a large frame doesn't evict every time.
        self.glyph_cache.max_added_tile_bytes = painted_bytes.max(MIN_SPRITE_EVICTION_BYTES);
    }

    /// Removes an image from the sprite atlas.
    pub fn drop_image(&mut self, data: Arc<RenderImage>) -> Result<()> {
        self.image_atlas_cache.request_drop(
            &data,
            self.sprite_atlas.as_ref(),
            &self.rendered_frame.painted_images,
            &self.rendered_frame.records,
        );

        Ok(())
    }

    pub(crate) fn reap_dropped_images(&mut self) {
        self.image_atlas_cache.reap_dropped_images(
            self.sprite_atlas.as_ref(),
            &self.rendered_frame.painted_images,
            &self.rendered_frame.records,
        );
    }

    #[cfg(test)]
    pub(crate) fn set_max_inactive_image_atlas_bytes(&mut self, max_bytes: usize) {
        self.image_atlas_cache.max_inactive_bytes = max_bytes;
    }

    #[cfg(test)]
    pub(crate) fn has_atlas_key(&self, key: &AtlasKey) -> bool {
        self.sprite_atlas.contains(key)
    }

    #[cfg(any(test, feature = "test-support"))]
    #[expect(missing_docs)]
    pub fn has_image_frame_atlas_entry(&self, image_id: ImageId, frame_index: usize) -> bool {
        let contains = |params: RenderImageParams| self.sprite_atlas.contains(&params.into());
        contains(RenderImageParams {
            image_id,
            frame_index,
        }) || frame_index == 0
            && self
                .image_atlas_cache
                .resident_tiles
                .iter()
                .any(|(key, tile)| {
                    matches!(key, ImageTileKey::Svg(key) if key.image_id == image_id)
                        && contains(tile.params)
                })
    }

    /// Returns whether every frame of an image is present in the sprite atlas.
    #[cfg(any(test, feature = "test-support"))]
    pub fn has_image_atlas_entry(&self, data: &RenderImage) -> bool {
        data.frame_count() > 0
            && (0..data.frame_count()).all(|frame| self.has_image_frame_atlas_entry(data.id, frame))
    }
}

#[cfg(test)]
mod tests {
    use crate::window::tests::PaintTestView;
    use crate::{
        AppContext as _, AtlasKey, Bounds, ContentMask, Context, Corners, DevicePixels, Entity,
        FontId, GlyphId, IntoElement, ParentElement, Pixels, PlatformAtlas as _, Point, Render,
        RenderGlyphParams, RenderImage, RenderSvgParams, ScaledPixels, SharedString, Styled,
        TestAppContext, Window, canvas, div, point, prelude::FluentBuilder as _, px, size,
    };
    use std::{
        borrow::Cow,
        cell::{Cell, RefCell},
        rc::Rc,
        sync::Arc,
    };

    #[gpui::test]
    fn image_crop_skips_empty_source_tile(cx: &mut TestAppContext) {
        let image = make_test_render_image(1, 4, 4);
        let (_, cx) = cx.add_window_view(|window, _| {
            let params = crate::RenderImageParams {
                image_id: image.id,
                frame_index: 0,
            };
            let tile = window
                .sprite_atlas
                .get_or_insert_with(AtlasKey::from(params), &mut || {
                    Ok(Some((
                        size(DevicePixels(0), DevicePixels(4)),
                        Cow::Borrowed(&[]),
                    )))
                })
                .unwrap()
                .expect("headless atlas should return a tile");
            assert!(tile.bounds.is_empty());
            AtlasTestView {
                image: Some(image),
                frame_index: Rc::new(Cell::new(0)),
                cached_child: None,
            }
        });

        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert!(window.rendered_frame.scene.polychrome_sprites.is_empty());
        });
    }

    #[gpui::test]
    fn test_large_animated_image_evicts_inactive_frames(cx: &mut TestAppContext) {
        let animation = make_test_render_image(3, 16, 16);
        let animation_id = animation.id;
        let active_frame = Rc::new(Cell::new(0usize));

        let (view, cx) = cx.add_window_view(|window, _| {
            window.set_max_inactive_image_atlas_bytes(2048);
            AtlasTestView {
                image: Some(animation.clone()),
                frame_index: active_frame.clone(),
                cached_child: None,
            }
        });

        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(animation_id, 0)));
        assert!(!cx.update(|window, _| window.has_image_frame_atlas_entry(animation_id, 1)));

        active_frame.set(1);
        view.update(cx, |_, cx| cx.notify());
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(!cx.update(|window, _| window.has_image_frame_atlas_entry(animation_id, 0)));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(animation_id, 1)));

        active_frame.set(2);
        view.update(cx, |_, cx| cx.notify());
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(!cx.update(|window, _| window.has_image_frame_atlas_entry(animation_id, 0)));
        assert!(!cx.update(|window, _| window.has_image_frame_atlas_entry(animation_id, 1)));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(animation_id, 2)));
    }

    #[gpui::test]
    fn test_small_animated_image_retains_frames_within_budget(cx: &mut TestAppContext) {
        let animation = make_test_render_image(3, 4, 4);
        let animation_id = animation.id;
        let active_frame = Rc::new(Cell::new(0usize));

        let (view, cx) = cx.add_window_view(|window, _| {
            window.set_max_inactive_image_atlas_bytes(4096);
            AtlasTestView {
                image: Some(animation.clone()),
                frame_index: active_frame.clone(),
                cached_child: None,
            }
        });

        for frame_index in 0..3 {
            active_frame.set(frame_index);
            view.update(cx, |_, cx| cx.notify());
            cx.update(|window, cx| window.draw(cx).clear(cx));
        }

        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(animation_id, 0)));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(animation_id, 1)));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(animation_id, 2)));
        assert_eq!(Arc::weak_count(&animation), 1);
        cx.update(|window, _| window.drop_image(animation.clone()).unwrap());
        assert_eq!(Arc::weak_count(&animation), 1);
        view.update(cx, |view, cx| {
            view.image = None;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(Arc::weak_count(&animation), 0);
    }

    #[gpui::test]
    fn test_inactive_static_images_evict_lru_above_budget(cx: &mut TestAppContext) {
        let image_a = make_test_render_image(1, 16, 16);
        let image_b = make_test_render_image(1, 16, 16);
        let image_c = make_test_render_image(1, 16, 16);
        let frame_index = Rc::new(Cell::new(0usize));

        let (view, cx) = cx.add_window_view(|window, _| {
            window.set_max_inactive_image_atlas_bytes(1024);
            AtlasTestView {
                image: Some(image_a.clone()),
                frame_index: frame_index.clone(),
                cached_child: None,
            }
        });

        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(image_a.id, 0)));

        view.update(cx, |view, cx| {
            view.image = Some(image_b.clone());
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(image_a.id, 0)));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(image_b.id, 0)));

        view.update(cx, |view, cx| {
            view.image = Some(image_c.clone());
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(!cx.update(|window, _| window.has_image_frame_atlas_entry(image_a.id, 0)));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(image_b.id, 0)));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(image_c.id, 0)));
        assert_eq!(Arc::weak_count(&image_a), 0);

        view.update(cx, |view, cx| {
            view.image = None;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let id = image_c.id;
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(id, 0)));
        drop(image_c);
        cx.update(|_, _| {});
        assert!(!cx.update(|window, _| window.has_image_frame_atlas_entry(id, 0)));
    }

    #[gpui::test]
    fn test_fully_clipped_images_skip_atlas_and_paint_recording(cx: &mut TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, _| {
            PaintTestView(Rc::new(|window| {
                let mask = ContentMask {
                    bounds: Bounds::new(point(px(0.), px(0.)), size(px(16.), px(16.))),
                };
                window.with_content_mask(Some(mask), |window| {
                    for (left, visible) in [(12., true), (16., false), (20., false)] {
                        let image = make_test_render_image(1, 8, 8);
                        let image_id = image.id;
                        let bounds = Bounds::new(point(px(left), px(0.)), size(px(8.), px(8.)));
                        let mut painted_buf = Vec::new();
                        window
                            .rendered_frame
                            .records
                            .collect_painted_images(&mut painted_buf);
                        let painted_images = painted_buf.len();
                        let sprites = window.rendered_frame.scene.polychrome_sprites.len();

                        window
                            .paint_image(bounds, bounds, Corners::default(), image, 0, false)
                            .unwrap();

                        window
                            .rendered_frame
                            .records
                            .collect_painted_images(&mut painted_buf);
                        assert_eq!(
                            window.has_image_frame_atlas_entry(image_id, 0),
                            visible,
                            "atlas entry at x={left}"
                        );
                        assert_eq!(
                            painted_buf.len() - painted_images,
                            usize::from(visible),
                            "paint record at x={left}"
                        );
                        assert_eq!(
                            window.rendered_frame.scene.polychrome_sprites.len() - sprites,
                            usize::from(visible),
                            "sprite at x={left}"
                        );
                    }
                });
            }))
        });

        cx.update(|window, cx| window.draw(cx).clear(cx));
    }

    #[gpui::test]
    fn test_dropping_last_render_image_arc_reaps_atlas_entry(cx: &mut TestAppContext) {
        let image = make_test_render_image(1, 8, 8);
        let image_id = image.id;
        let frame_index = Rc::new(Cell::new(0usize));

        let (view, cx) = cx.add_window_view(|_, _| AtlasTestView {
            image: Some(image.clone()),
            frame_index: frame_index.clone(),
            cached_child: None,
        });

        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(image_id, 0)));

        view.update(cx, |view, cx| {
            view.image = None;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(image_id, 0)));

        drop(image);
        cx.update(|_, _| {});
        assert!(!cx.update(|window, _| window.has_image_frame_atlas_entry(image_id, 0)));
    }

    #[gpui::test]
    fn test_drop_image_survives_repaint_until_inactive(cx: &mut TestAppContext) {
        let image = make_test_render_image(1, 8, 8);
        let (view, cx) = cx.add_window_view(|_, _| AtlasTestView {
            image: Some(image.clone()),
            frame_index: Default::default(),
            cached_child: None,
        });

        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            window.drop_image(image.clone()).unwrap();
            assert!(window.has_image_atlas_entry(&image));

            window.refresh();
            window.draw(cx).clear(cx);
            assert!(window.has_image_atlas_entry(&image));
        });

        view.update(cx, |view, cx| {
            view.image = None;
            cx.notify();
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert!(!window.has_image_atlas_entry(&image));
        });
        assert_eq!(Arc::weak_count(&image), 0);
    }

    #[gpui::test]
    fn test_app_drop_image_with_none_reaches_current_window_and_respects_cached_paint(
        cx: &mut TestAppContext,
    ) {
        let image = make_test_render_image(1, 8, 8);
        let image_id = image.id;
        let frame_index = Rc::new(Cell::new(0usize));
        let child_render_count = Rc::new(Cell::new(0usize));

        let (view, cx) = cx.add_window_view(|_, cx| {
            let cached_child = cx.new(|_| CachedImageChild {
                image: Some(image.clone()),
                render_count: child_render_count.clone(),
            });
            AtlasTestView {
                image: None,
                frame_index: frame_index.clone(),
                cached_child: Some(cached_child),
            }
        });

        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(child_render_count.get(), 1);
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(image_id, 0)));

        cx.update(|_, cx| cx.drop_image(image.clone(), None));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(image_id, 0)));

        view.update(cx, |_, cx| cx.notify());
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(child_render_count.get(), 1);
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(image_id, 0)));

        view.update(cx, |view, cx| {
            view.cached_child = None;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(!cx.update(|window, _| window.has_image_frame_atlas_entry(image_id, 0)));
        drop(image);
    }

    #[gpui::test]
    fn test_scale_factor_change_evicts_stale_glyphs_and_svgs(cx: &mut TestAppContext) {
        let image = make_test_render_image(1, 8, 8);
        let image_id = image.id;
        let frame_index = Rc::new(Cell::new(0usize));

        let (_view, cx) = cx.add_window_view(|_, _| AtlasTestView {
            image: Some(image.clone()),
            frame_index: frame_index.clone(),
            cached_child: None,
        });

        let initial_scale = cx.update(|window, _| window.scale_factor());
        let stale_glyph = AtlasKey::Glyph(RenderGlyphParams {
            font_id: FontId(0),
            glyph_id: GlyphId(1),
            font_size: px(14.),
            subpixel_variant: Point::default(),
            scale_factor: initial_scale,
            is_emoji: false,
            subpixel_rendering: false,
            dilation: 0,
        });
        let stale_svg = AtlasKey::Svg(RenderSvgParams {
            path: SharedString::from("icons/test.svg"),
            size: size(DevicePixels(32), DevicePixels(32)),
        });

        cx.update(|window, cx| {
            window
                .sprite_atlas
                .get_or_insert_with(stale_glyph.clone(), &mut || {
                    Ok(Some((
                        size(DevicePixels(8), DevicePixels(8)),
                        Cow::Owned(vec![255; 64]),
                    )))
                })
                .unwrap();
            window
                .sprite_atlas
                .get_or_insert_with(stale_svg.clone(), &mut || {
                    Ok(Some((
                        size(DevicePixels(32), DevicePixels(32)),
                        Cow::Owned(vec![255; 32 * 32]),
                    )))
                })
                .unwrap();
            window.draw(cx).clear(cx);
        });

        assert!(cx.update(|window, _| window.has_atlas_key(&stale_glyph)));
        assert!(cx.update(|window, _| window.has_atlas_key(&stale_svg)));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(image_id, 0)));

        cx.update(|window, cx| {
            window.set_scale_factor(initial_scale + 1.0);
            window.draw(cx).clear(cx);
        });

        assert!(!cx.update(|window, _| window.has_atlas_key(&stale_glyph)));
        assert!(!cx.update(|window, _| window.has_atlas_key(&stale_svg)));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(image_id, 0)));
    }

    /// Paints an icon and a glyph at the size in `extent`, in black, and a cached child in white.
    struct SizedSprites {
        extent: Rc<Cell<f32>>,
        child: Option<Entity<SizedSprites>>,
    }

    impl Render for SizedSprites {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let extent = self.extent.get();
            let color = if self.child.is_some() {
                crate::black()
            } else {
                crate::white()
            };
            let sprites = canvas(
                |_, _, _| {},
                move |_, _, window, cx| {
                    let icon = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 8 8"><path d="M0 0h8v8H0z"/></svg>"#;
                    window
                        .paint_svg(
                            Bounds::new(Point::default(), size(px(extent), px(extent))),
                            "icon.svg".into(),
                            Some(icon),
                            crate::TransformationMatrix::unit(),
                            color,
                            cx,
                        )
                        .unwrap();
                    let origin = point(px(20.), px(20.));
                    window
                        .paint_glyph(origin, FontId(1), GlyphId(1), px(extent), color)
                        .unwrap();
                },
            )
            .size_full();
            let style = crate::StyleRefinement::default().absolute().size_full();
            div()
                .size_full()
                .child(sprites)
                .children(self.child.clone().map(|child| child.cached(style)))
        }
    }

    #[gpui::test]
    fn root_sprites_survive_atlas_eviction(cx: &mut TestAppContext) {
        use crate::TextRenderingMode::{Grayscale, Subpixel};

        let text_system = crate::text_system::font_resolution_tests::CountingTextSystem::new(1);
        let mut cx = TestAppContext::build_with_text_system(
            cx.dispatcher.clone(),
            None,
            Arc::new(text_system),
        );
        let window = cx.add_window(|_, _| {
            PaintTestView(Rc::new(|window| {
                window
                    .paint_glyph(
                        point(px(4.), px(12.)),
                        FontId(1),
                        GlyphId(1),
                        px(12.),
                        crate::black(),
                    )
                    .unwrap();
                window
                    .paint_emoji(point(px(32.), px(12.)), FontId(1), GlyphId(2), px(12.))
                    .unwrap();
            }))
        });
        cx.platform()
            .expect_window(window.into())
            .simulate_subpixel_rendering_support(true);
        cx.update_window(window.into(), |_, window, cx| {
            for mode in [Grayscale, Subpixel] {
                cx.set_text_rendering_mode(mode);
                window.glyph_cache.added_tile_bytes = super::MIN_SPRITE_EVICTION_BYTES + 1;
                window.draw(cx).clear(cx);
                let scene = &window.rendered_frame.scene;
                let glyph = if mode == Subpixel {
                    scene.subpixel_sprites[0].tile
                } else {
                    scene.monochrome_sprites[0].tile
                };
                for tile in [glyph, scene.polychrome_sprites[0].tile] {
                    assert!(window.sprite_atlas.texture_bytes(tile.texture_id) > 0);
                }
            }
        })
        .unwrap();
        cx.quit();
    }

    #[gpui::test]
    fn sprites_of_past_sizes_leave_the_atlas(cx: &mut TestAppContext) {
        let text_system = crate::text_system::font_resolution_tests::CountingTextSystem::new(1);
        let mut test_cx = TestAppContext::build_with_text_system(
            cx.dispatcher.clone(),
            None,
            Arc::new(text_system),
        );
        let extent = Rc::new(Cell::new(0.));
        let (view, cx) = test_cx.add_window_view(|_, cx| SizedSprites {
            extent: extent.clone(),
            child: Some(cx.new(|_| SizedSprites {
                extent: Rc::new(Cell::new(16.)),
                child: None,
            })),
        });

        let mut child_tiles = None;
        let mut most_sprites = 0;
        for frame in 0..60 {
            // Every fourth frame returns to the first size, whose sprites may be gone by then.
            let step = if frame % 4 == 3 { 0 } else { frame };
            extent.set(200. + step as f32);
            view.update(cx, |_, cx| cx.notify());
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                let mut keys = Vec::new();
                window.sprite_atlas.remove_where(&mut |key| {
                    keys.push(key.clone());
                    false
                });
                most_sprites = most_sprites.max(keys.len());
                let tiles: Vec<_> = keys
                    .into_iter()
                    .filter_map(|key| {
                        window
                            .sprite_atlas
                            .get_or_insert_with(key, &mut || Ok(None))
                            .unwrap()
                    })
                    .collect();
                let painted = &window.rendered_frame.scene.monochrome_sprites;
                assert_eq!(painted.len(), 4);
                assert!(painted.iter().all(|sprite| tiles.contains(&sprite.tile)));
                let child: Vec<_> = painted
                    .iter()
                    .filter(|sprite| sprite.color == crate::white())
                    .map(|sprite| sprite.tile)
                    .collect();
                assert_eq!(child.len(), 2);
                assert_eq!(*child_tiles.get_or_insert(child.clone()), child);
            });
        }
        assert!(
            most_sprites < 60,
            "{most_sprites} sprites stayed in the atlas"
        );
        test_cx.quit();
    }

    #[gpui::test]
    fn sprites_of_past_sizes_take_less_than_4_mib(cx: &mut TestAppContext) {
        let text_system = crate::text_system::font_resolution_tests::CountingTextSystem::new(1);
        let mut test_cx = TestAppContext::build_with_text_system(
            cx.dispatcher.clone(),
            None,
            Arc::new(text_system),
        );
        let extent = Rc::new(Cell::new(0.));
        let (view, cx) = test_cx.add_window_view(|_, _| SizedSprites {
            extent: extent.clone(),
            child: None,
        });

        let mut added_bytes = 0;
        let mut most_bytes = 0;
        let mut seen = std::collections::HashSet::new();
        for frame in 0..60 {
            extent.set(200. + frame as f32);
            view.update(cx, |_, cx| cx.notify());
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                let mut keys = Vec::new();
                window.sprite_atlas.remove_where(&mut |key| {
                    keys.push(key.clone());
                    false
                });
                let mut bytes = 0;
                for key in keys {
                    let tile = window
                        .sprite_atlas
                        .get_or_insert_with(key.clone(), &mut || Ok(None))
                        .unwrap()
                        .unwrap();
                    let size = tile.bounds.size;
                    let tile_bytes = size.width.0 as usize * size.height.0 as usize;
                    bytes += tile_bytes;
                    if seen.insert(key) {
                        added_bytes += tile_bytes;
                    }
                }
                most_bytes = most_bytes.max(bytes);
            });
        }
        // Past sizes leave once 2 MiB are added, so they and the shown ones stay under 4 MiB.
        let limit = 4 * 1024 * 1024;
        assert!(added_bytes > 2 * limit, "{added_bytes} bytes were added");
        assert!(most_bytes < limit, "{most_bytes} bytes stayed in the atlas");
        test_cx.quit();
    }

    #[gpui::test]
    fn evicting_unused_sprites_keeps_uncached_root_sprites(cx: &mut TestAppContext) {
        let text_system = crate::text_system::font_resolution_tests::CountingTextSystem::new(1);
        let mut test_cx = TestAppContext::build_with_text_system(
            cx.dispatcher.clone(),
            None,
            Arc::new(text_system),
        );
        let (view, cx) = test_cx.add_window_view(|_, _| SizedSprites {
            extent: Rc::new(Cell::new(16.)),
            child: None,
        });
        view.update(cx, |_, cx| cx.notify());
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert_eq!(window.rendered_frame.scene.monochrome_sprites.len(), 2);
            assert_eq!(window.glyph_cache.entries.len(), 1);

            window.glyph_cache.added_tile_bytes = window.glyph_cache.max_added_tile_bytes + 1;
            window.evict_unused_sprites();
            assert_eq!(window.glyph_cache.entries.len(), 1);

            let mut keys = Vec::new();
            window.sprite_atlas.remove_where(&mut |key| {
                keys.push(key.clone());
                false
            });
            let live_tiles: Vec<_> = keys
                .into_iter()
                .filter_map(|key| {
                    window
                        .sprite_atlas
                        .get_or_insert_with(key, &mut || Ok(None))
                        .unwrap()
                })
                .collect();
            for sprite in &window.rendered_frame.scene.monochrome_sprites {
                assert!(live_tiles.contains(&sprite.tile));
            }
        });
        test_cx.quit();
    }

    #[gpui::test]
    fn evicting_unused_sprites_shrinks_oversized_glyph_cache(cx: &mut TestAppContext) {
        struct Empty;
        impl Render for Empty {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
            }
        }

        let text_system = crate::text_system::font_resolution_tests::CountingTextSystem::new(1);
        let mut test_cx = TestAppContext::build_with_text_system(
            cx.dispatcher.clone(),
            None,
            Arc::new(text_system),
        );
        let (view, cx) = test_cx.add_window_view(|_, _| SizedSprites {
            extent: Rc::new(Cell::new(16.)),
            child: None,
        });
        view.update(cx, |_, cx| cx.notify());

        let fill_stale = |window: &mut Window| {
            let stale = super::super::CachedGlyph {
                raster_bounds: Bounds::default(),
                tile: None,
            };
            for index in 0..4_096u32 {
                window.glyph_cache.entries.insert(
                    RenderGlyphParams {
                        font_id: FontId(1),
                        glyph_id: GlyphId(100 + index),
                        font_size: px(16.),
                        subpixel_variant: Point::default(),
                        scale_factor: 1.0,
                        is_emoji: false,
                        subpixel_rendering: false,
                        dilation: 0,
                    }
                    .key(),
                    stale,
                );
            }
            window.glyph_cache.entries.capacity()
        };

        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert_eq!(window.glyph_cache.entries.len(), 1);

            let peak_capacity = fill_stale(window);
            assert!(peak_capacity >= 4_096);
            window.glyph_cache.added_tile_bytes = window.glyph_cache.max_added_tile_bytes + 1;
            window.evict_unused_sprites();
            assert_eq!(window.glyph_cache.entries.len(), 1);
            assert!(
                window.glyph_cache.entries.capacity() < peak_capacity / 4,
                "expected capacity < {}, got {}",
                peak_capacity / 4,
                window.glyph_cache.entries.capacity()
            );

            window.replace_root(cx, |_, _| Empty);
            window.draw(cx).clear(cx);
            let peak_capacity = fill_stale(window);
            assert!(peak_capacity >= 4_096);
            window.glyph_cache.added_tile_bytes = window.glyph_cache.max_added_tile_bytes + 1;
            window.evict_unused_sprites();
            assert!(window.glyph_cache.entries.is_empty());
            assert_eq!(window.glyph_cache.entries.capacity(), 0);
        });
        test_cx.quit();
    }

    fn test_svg_image(cx: &TestAppContext) -> Arc<RenderImage> {
        cx.read(crate::App::svg_renderer)
            .render_single_frame(
                br#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"/>"#,
                1.0,
            )
            .unwrap()
    }

    struct CroppedSvg {
        image: Arc<RenderImage>,
        clip: Bounds<Pixels>,
        full: Bounds<Pixels>,
    }

    impl Render for CroppedSvg {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let Self { image, clip, full } = self;
            let (image, clip, full) = (image.clone(), *clip, *full);
            canvas(
                |_, _, _| (),
                move |_, _, window, _| {
                    window
                        .paint_image(clip, full, Corners::default(), image, 0, false)
                        .unwrap();
                },
            )
            .size_full()
        }
    }

    #[gpui::test]
    fn exact_svg_crop_stays_inside_the_fractional_image_edge(cx: &mut TestAppContext) {
        let image = test_svg_image(cx);
        let window = cx.add_empty_window();
        window.simulate_scale_factor_change(1.25);
        let full = Bounds::new(Point::default(), size(px(10.8), px(8.)));
        let view = window.update(|window, cx| {
            window.replace_root(cx, |_, _| CroppedSvg {
                image,
                clip: full,
                full,
            })
        });
        window.run_until_parked();
        window.update(|window, cx| {
            let tile = window.rendered_frame.scene.polychrome_sprites[0].tile;
            assert_eq!(tile.bounds.size, size(DevicePixels(13), DevicePixels(10)));
            view.update(cx, |view, _| {
                view.clip = Bounds::new(point(px(2.1), px(0.)), size(px(20.), px(8.)));
            });
            window.draw(cx).clear(cx);
            let crop = window.rendered_frame.scene.polychrome_sprites[0];
            assert_eq!(crop.tile.bounds.bottom_right(), tile.bounds.bottom_right());
            assert_eq!(
                crop.bounds.origin,
                point(ScaledPixels(3.), ScaledPixels(0.))
            );
            assert_eq!(
                crop.tile.bounds.size,
                size(DevicePixels(10), DevicePixels(10))
            );
            assert_eq!(
                crop.bounds.size.map(DevicePixels::from),
                crop.tile.bounds.size
            );
        });
    }

    #[gpui::test]
    fn capped_svg_crops_include_the_last_texel(cx: &mut TestAppContext) {
        let image = cx.read(crate::App::svg_renderer).render_single_frame(
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100"><rect x="65" width="35" height="100"/></svg>"#,
            1.,
        ).unwrap();
        let window = cx.add_empty_window();
        window.simulate_scale_factor_change(1.);
        let full = Bounds::new(point(px(-1.), px(-9999.)), size(px(2.), px(10000.)));
        let atlas = Rc::new(ImageUploadAtlas::default());
        let view = window.update(|window, cx| {
            window.sprite_atlas = atlas.clone();
            window.replace_root(cx, |_, _| CroppedSvg {
                image,
                clip: full,
                full,
            })
        });
        window.run_until_parked();
        window.update(|window, cx| {
            let tile = window.rendered_frame.scene.polychrome_sprites[0].tile;
            assert_eq!(tile.bounds.size, size(DevicePixels(1), DevicePixels(8192)));
            assert!(atlas.uploads.borrow().contains(&(tile.bounds.size, true)));
            view.update(cx, |view, _| {
                view.clip = Bounds::new(Point::default(), size(px(1.), px(1.)));
            });
            window.draw(cx).clear(cx);
            let crop = window.rendered_frame.scene.polychrome_sprites[0].tile;
            assert_eq!(crop.bounds.size, size(DevicePixels(1), DevicePixels(1)));
            assert_eq!(crop.bounds.bottom_right(), tile.bounds.bottom_right());
        });
    }

    #[gpui::test]
    fn equivalent_capped_svg_sizes_reuse_the_raster(cx: &mut TestAppContext) {
        let image = test_svg_image(cx);
        for ((w, h), (w2, h2), (width, height)) in [
            ((5120, 5120), (6144, 6144), (4096, 4096)),
            ((1, 10000), (1, 12000), (1, 8192)),
        ] {
            let window = cx.add_empty_window();
            window.simulate_scale_factor_change(1.);
            let full = Bounds::new(Point::default(), size(px(w as f32), px(h as f32)));
            let view = window.update(|window, cx| {
                window.replace_root(cx, |_, _| CroppedSvg {
                    image: image.clone(),
                    clip: full,
                    full,
                })
            });
            window.run_until_parked();
            window.update(|window, cx| {
                let tile = window.rendered_frame.scene.polychrome_sprites[0].tile;
                assert_eq!(
                    tile.bounds.size,
                    size(DevicePixels(width), DevicePixels(height))
                );
                view.update(cx, |view, _| {
                    view.full.size = size(px(w2 as f32), px(h2 as f32));
                    view.clip = view.full;
                });
                window.draw(cx).clear(cx);
                let sprite = window.rendered_frame.scene.polychrome_sprites[0];
                assert_eq!(
                    sprite.bounds.size.map(DevicePixels::from),
                    size(DevicePixels(w2), DevicePixels(h2))
                );
                assert_eq!(sprite.tile, tile);
            });
        }
    }

    #[gpui::test]
    fn svg_image_respects_atlas_limit(cx: &mut TestAppContext) {
        let image = test_svg_image(cx);
        let window = cx.add_empty_window();
        window.simulate_scale_factor_change(1.);
        let atlas = Rc::new(ImageUploadAtlas {
            limit: Some(DevicePixels(32)),
            ..Default::default()
        });
        window.update(|window, cx| {
            window.sprite_atlas = atlas.clone();
            let full = Bounds::new(Point::default(), size(px(80.), px(40.)));
            let view = window.replace_root(cx, |_, _| CroppedSvg {
                image: image.clone(),
                clip: full,
                full,
            });
            for width in [80., 80., 100.] {
                view.update(cx, |view, _| {
                    view.full.size = size(px(width), px(width / 2.));
                    view.clip = view.full;
                });
                window.draw(cx).clear(cx);
                let sprite = window.rendered_frame.scene.polychrome_sprites[0];
                assert_eq!(
                    sprite.tile.bounds.size,
                    size(DevicePixels(32), DevicePixels(16))
                );
                assert_eq!(
                    sprite.bounds.size,
                    size(ScaledPixels(width), ScaledPixels(width / 2.))
                );
            }
            assert_eq!(atlas.uploads.borrow().len(), 1);
            atlas.remove_where(&mut |_| true);
            atlas.reject_next.set(true);
            window.draw(cx).clear(cx);
            assert_eq!(
                window.rendered_frame.scene.polychrome_sprites[0]
                    .tile
                    .bounds
                    .size,
                size(DevicePixels(16), DevicePixels(16))
            );
            window.draw(cx).clear(cx);
            assert_eq!(
                window.rendered_frame.scene.polychrome_sprites[0]
                    .tile
                    .bounds
                    .size,
                size(DevicePixels(32), DevicePixels(16))
            );
            assert_eq!(Arc::weak_count(&image), 1);
            window.drop_image(image.clone()).unwrap();
            assert_eq!(Arc::weak_count(&image), 1);
            view.update(cx, |view, _| view.clip = Bounds::default());
            window.draw(cx).clear(cx);
            assert_eq!(Arc::weak_count(&image), 0);
        });
    }

    #[gpui::test]
    fn svg_with_empty_bounds_paints_nothing(cx: &mut TestAppContext) {
        struct Collapsed;
        impl Render for Collapsed {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                canvas(
                    |_, _, _| (),
                    |_, _, window, cx| {
                        for size in [size(px(0.), px(16.)), size(px(16.), px(0.))] {
                            window
                                .paint_svg(
                                    Bounds::new(point(px(0.), px(0.)), size),
                                    "collapsed".into(),
                                    Some(br#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>"#),
                                    crate::TransformationMatrix::unit(),
                                    crate::white(),
                                    cx,
                                )
                                .unwrap();
                        }
                    },
                )
                .size_full()
            }
        }
        let window = cx.add_empty_window();
        window.update(|window, cx| {
            window.replace_root(cx, |_, _| Collapsed);
            window.draw(cx).clear(cx);
            assert!(window.rendered_frame.scene.monochrome_sprites.is_empty());
        });
    }

    #[gpui::test]
    fn monochrome_svg_respects_atlas_limit(cx: &mut TestAppContext) {
        struct Portrait;
        impl Render for Portrait {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                canvas(
                    |_, _, _| (),
                    |_, _, window, cx| {
                        window.paint_svg(
                            Bounds::new(point(px(0.), px(20.)), size(px(30.), px(30.))),
                            "portrait".into(),
                            Some(br#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="3"/>"#),
                            crate::TransformationMatrix::unit(),
                            crate::white(),
                            cx,
                        ).unwrap();
                    },
                ).size_full()
            }
        }
        let window = cx.add_empty_window();
        window.simulate_scale_factor_change(1.);
        let atlas = Rc::new(ImageUploadAtlas {
            limit: Some(DevicePixels(64)),
            ..Default::default()
        });
        window.update(|window, cx| {
            window.sprite_atlas = atlas.clone();
            window.replace_root(cx, |_, _| Portrait);
            for _ in 0..2 {
                window.draw(cx).clear(cx);
                let sprite = &window.rendered_frame.scene.monochrome_sprites[0];
                assert_eq!(
                    sprite.tile.bounds.size,
                    size(DevicePixels(21), DevicePixels(64))
                );
                assert_eq!(
                    sprite.bounds.size,
                    size(ScaledPixels(30.), ScaledPixels(90.))
                );
                assert_eq!(sprite.bounds.origin.y, ScaledPixels(-10.));
            }
            assert_eq!(atlas.uploads.borrow().len(), 1);
            atlas.remove_where(&mut |_| true);
            window.draw(cx).clear(cx);
            assert_eq!(atlas.uploads.borrow().len(), 2);
        });
    }

    #[test]
    fn shrinking_single_pixel_samples_preserves_visible_color_only() {
        let visible = [9, 80, 17, 1];
        let clear = [45, 32, 90, 0];
        let pixels = [visible, clear, visible, clear];
        let (_, result) = super::shrink_to_fit(
            size(DevicePixels(4), DevicePixels(1)),
            pixels.as_flattened(),
            false,
            DevicePixels(3),
        );
        assert_eq!(result.as_ref(), [visible, [0; 4], visible].as_flattened());
    }

    #[gpui::test]
    fn image_larger_than_the_atlas_limit_is_shrunk_to_fit(cx: &mut TestAppContext) {
        let (red, clear_blue, green) = ([0, 0, 255, 255], [255, 0, 0, 0], [0, 255, 0, 255]);
        let pixels = [
            [red, clear_blue, green, green],
            [clear_blue, red, green, green],
        ];
        let frame = crate::ImageFrame::from_bgra(
            4,
            2,
            pixels.as_flattened().as_flattened().to_vec(),
            std::time::Duration::ZERO,
        )
        .unwrap();
        let image = Arc::new(RenderImage::from_frames([frame]));
        let atlas = Rc::new(ImageUploadAtlas {
            limit: Some(DevicePixels(2)),
            ..Default::default()
        });
        let window = cx.add_empty_window();
        window.update(|window, cx| {
            window.sprite_atlas = atlas.clone();
            window.replace_root(cx, |_, _| AtlasTestView {
                image: Some(image),
                frame_index: Rc::new(Cell::new(0)),
                cached_child: None,
            });
            window.draw(cx).clear(cx);

            let sprites = &window.rendered_frame.scene.polychrome_sprites;
            assert_eq!(sprites.len(), 1);
            assert_eq!(
                sprites[0].tile.bounds.size,
                size(DevicePixels(2), DevicePixels(1))
            );
            // Transparent pixels lower the alpha, but don't tint the color.
            assert_eq!(
                *atlas.last_pixels.borrow(),
                [0, 0, 128, 128, 0, 255, 0, 255]
            );
        });
    }

    #[gpui::test]
    fn premultiplied_images_upload_their_own_pixels(cx: &mut TestAppContext) {
        let pixels = [100, 50, 25, 128, 0, 0, 0, 0];
        for (limit, expected) in [
            (2, pixels.as_slice()),
            // Averaging needs no weights, because clear pixels hold no color.
            (1, &[50, 25, 13, 64]),
        ] {
            let image = crate::BgraImage::keep_premultiplied(2, 1, pixels.to_vec()).unwrap();
            assert!(image.is_premultiplied());
            let image = Arc::new(RenderImage::from_frames([crate::ImageFrame {
                image,
                delay: std::time::Duration::ZERO,
            }]));
            let atlas = Rc::new(ImageUploadAtlas {
                limit: Some(DevicePixels(limit)),
                ..Default::default()
            });
            let window = cx.add_empty_window();
            window.update(|window, cx| {
                window.sprite_atlas = atlas.clone();
                window.replace_root(cx, |_, _| AtlasTestView {
                    image: Some(image),
                    frame_index: Rc::new(Cell::new(0)),
                    cached_child: None,
                });
                window.draw(cx).clear(cx);
                assert_eq!(*atlas.last_pixels.borrow(), expected);
                assert_eq!(atlas.last_borrowed.get(), limit == 2);
            });
        }
    }

    #[gpui::test]
    fn image_upload_borrows_opaque_pixels_with_clear_gaps(cx: &mut TestAppContext) {
        for (last, expected, borrowed) in [
            ([0; 4], [0; 4], true),
            ([1, 0, 0, 0], [0; 4], false),
            ([200, 100, 50, 128], [100, 50, 25, 128], false),
        ] {
            let mut pixels = [[10, 20, 30, 255]; 129];
            pixels[0] = [0; 4];
            pixels[128] = last;
            let frame = crate::ImageFrame::from_bgra(
                129,
                1,
                pixels.as_flattened().to_vec(),
                std::time::Duration::ZERO,
            )
            .unwrap();
            let image = Arc::new(RenderImage::from_frames([frame]));
            let atlas = Rc::new(ImageUploadAtlas::default());
            let window = cx.add_empty_window();
            window.update(|window, cx| {
                window.sprite_atlas = atlas.clone();
                window.replace_root(cx, |_, _| AtlasTestView {
                    image: Some(image),
                    frame_index: Rc::new(Cell::new(0)),
                    cached_child: None,
                });
                window.draw(cx).clear(cx);
                pixels[128] = expected;
                assert_eq!(*atlas.last_pixels.borrow(), pixels.as_flattened());
                assert_eq!(atlas.last_borrowed.get(), borrowed);
            });
        }
    }

    #[gpui::test]
    fn images_are_uploaded_and_drawn_with_premultiplied_alpha(cx: &mut TestAppContext) {
        let pixels = [[200, 100, 50, 128], [255, 255, 255, 0]].concat();
        let frame = crate::ImageFrame::from_bgra(2, 1, pixels, std::time::Duration::ZERO).unwrap();
        let bitmap = Arc::new(RenderImage::from_frames([frame]));
        let svg = cx.read(crate::App::svg_renderer).render_single_frame(
            br##"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"><rect width="1" height="1" fill="#3264c8" fill-opacity=".5"/></svg>"##,
            1.,
        ).unwrap();
        for (image, expected) in [
            (bitmap, vec![100, 50, 25, 128, 0, 0, 0, 0]),
            (svg, vec![100, 50, 25, 128]),
        ] {
            let bounds = Bounds::new(Point::default(), image.render_size(0));
            let atlas = Rc::new(ImageUploadAtlas::default());
            let window = cx.add_empty_window();
            window.simulate_scale_factor_change(1.);
            window.update(|window, cx| {
                window.sprite_atlas = atlas.clone();
                window.replace_root(cx, |_, _| CroppedSvg {
                    image,
                    clip: bounds,
                    full: bounds,
                });
                window.draw(cx).clear(cx);
                assert_eq!(*atlas.last_pixels.borrow(), expected);
                let sprite = window.rendered_frame.scene.polychrome_sprites[0];
                assert_eq!(sprite, sprite.with_premultiplied_alpha());
            });
        }
    }

    #[derive(Default)]
    struct ImageUploadAtlas {
        atlas: crate::HeadlessAtlas,
        limit: Option<DevicePixels>,
        reject_next: Cell<bool>,
        uploads: RefCell<Vec<(crate::Size<DevicePixels>, bool)>>,
        last_pixels: RefCell<Vec<u8>>,
        last_borrowed: Cell<bool>,
    }

    impl crate::PlatformAtlas for ImageUploadAtlas {
        fn max_texture_dimension(&self) -> DevicePixels {
            self.limit
                .unwrap_or_else(|| self.atlas.max_texture_dimension())
        }

        fn get_or_insert_with<'a>(
            &self,
            key: AtlasKey,
            build: &mut dyn FnMut() -> anyhow::Result<
                Option<(crate::Size<DevicePixels>, Cow<'a, [u8]>)>,
            >,
        ) -> anyhow::Result<Option<crate::AtlasTile>> {
            let limit = self.max_texture_dimension();
            self.atlas.get_or_insert_with(key, &mut || {
                let Some((size, bytes)) = build()? else {
                    return Ok(None);
                };
                let covered = bytes.chunks_exact(4).any(|pixel| pixel[3] > 0);
                self.uploads.borrow_mut().push((size, covered));
                *self.last_pixels.borrow_mut() = bytes.to_vec();
                self.last_borrowed.set(matches!(bytes, Cow::Borrowed(_)));
                if size.width.max(size.height) > limit || self.reject_next.take() {
                    return Ok(None);
                }
                Ok(Some((size, bytes)))
            })
        }

        fn remove(&self, key: &AtlasKey) {
            self.atlas.remove(key);
        }

        fn remove_where(&self, predicate: &mut dyn FnMut(&AtlasKey) -> bool) {
            self.atlas.remove_where(predicate);
        }

        fn texture_bytes(&self, texture_id: crate::AtlasTextureId) -> usize {
            self.atlas.texture_bytes(texture_id)
        }

        fn take_glyphs_invalidated(&self) -> bool {
            self.atlas.take_glyphs_invalidated()
        }
    }

    #[gpui::test]
    fn fully_clipped_svg_skips_requests_and_releases_active_tiles(cx: &mut TestAppContext) {
        struct MaskedImage(Arc<RenderImage>, bool);

        impl Render for MaskedImage {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let image = self.0.clone();
                let clipped = self.1;
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, _| {
                        let mask = ContentMask {
                            bounds: Bounds::new(bounds.top_right(), bounds.size),
                        };
                        window.with_content_mask(clipped.then_some(mask), |window| {
                            window
                                .paint_image(bounds, bounds, Corners::default(), image, 0, false)
                                .unwrap();
                        });
                    },
                )
                .size(px(32.))
            }
        }

        let image = test_svg_image(cx);
        let (root, cx) = cx.add_window_view(|_, _| MaskedImage(image.clone(), true));
        cx.update(|window, _| {
            window.set_max_inactive_image_atlas_bytes(0);
            assert!(!window.has_image_atlas_entry(&image));
        });
        for clipped in [false, true] {
            root.update(cx, |root, cx| {
                root.1 = clipped;
                cx.notify();
            });
            cx.run_until_parked();
            cx.update(|window, _| {
                assert_eq!(window.has_image_atlas_entry(&image), !clipped);
                assert_eq!(window.rendered_frame.painted_images.is_empty(), clipped);
                assert_eq!(Arc::weak_count(&image), usize::from(!clipped));
            });
        }
    }

    #[gpui::test]
    fn test_paint_image_skips_missing_atlas_tile(cx: &mut TestAppContext) {
        let image = make_test_render_image(1, 8, 8);
        let params = crate::RenderImageParams {
            image_id: image.id,
            frame_index: 0,
        };
        let atlas = Rc::new(FixedTextureBytesAtlas::new(0));
        let window = cx.add_empty_window();
        window.update(|window, cx| {
            window.sprite_atlas = atlas.clone();
            window.replace_root(cx, |_, _| AtlasTestView {
                image: Some(image),
                frame_index: Rc::new(Cell::new(0)),
                cached_child: None,
            });

            window.draw(cx).clear(cx);
            assert!(window.rendered_frame.scene.polychrome_sprites.is_empty());
            assert!(window.rendered_frame.painted_images.is_empty());

            atlas.insert_image_on_texture(params, 0).unwrap();
            window.draw(cx).clear(cx);
            assert_eq!(window.rendered_frame.scene.polychrome_sprites.len(), 1);
        });
    }

    #[test]
    fn dropped_images_survive_only_while_their_tiles_are_painted() {
        let atlas = FixedTextureBytesAtlas::new(1024);
        let mut cache = super::WindowImageAtlasCache::new(4096);
        let mut records = super::FrameRecords::default();
        let keys: Vec<_> = (0..64)
            .map(|i| atlas.record(&mut cache, &make_test_render_image(1, 1, 1), i))
            .collect();
        for &key in &keys[16..48] {
            records.push_painted_image(key);
        }
        cache.reap_dropped_images(&atlas, &keys[..32], &records);
        for (i, key) in keys.iter().enumerate() {
            assert_eq!(cache.resident_tiles.contains_key(key), i < 48);
        }
        let records = super::FrameRecords::default();
        cache.reap_dropped_images(&atlas, &keys[32..40], &records);
        assert_eq!(cache.resident_tiles.len(), 8);
        for key in &keys[32..40] {
            assert!(cache.resident_tiles.contains_key(key));
        }
        cache.reap_dropped_images(&atlas, &[], &records);
        assert!(cache.resident_tiles.is_empty());
        assert!(atlas.keys.borrow().is_empty());
    }

    #[test]
    fn dropping_an_absent_image_skips_platform_removal() {
        let atlas = FixedTextureBytesAtlas::new(1024);
        let mut cache = super::WindowImageAtlasCache::new(4096);
        let visible = make_test_render_image(1, 8, 8);
        let visible_key = atlas.record(&mut cache, &visible, 0);
        let mut records = super::FrameRecords::default();
        records.push_painted_image(visible_key);

        let elsewhere = make_test_render_image(1, 8, 8);
        cache.request_drop(&elsewhere, &atlas, &[visible_key], &records);
        cache.request_drop(&elsewhere, &atlas, &[], &records);

        assert_eq!(atlas.removals.get(), 0);
    }

    #[test]
    fn dropping_a_platform_only_image_respects_paints() {
        let atlas = FixedTextureBytesAtlas::new(1024);
        let mut cache = super::WindowImageAtlasCache::new(4096);
        let visible = make_test_render_image(1, 8, 8);
        let visible_key = atlas.record(&mut cache, &visible, 0);
        let image = make_test_render_image(1, 8, 8);
        let params = crate::RenderImageParams {
            image_id: image.id,
            frame_index: 0,
        };
        let key = super::ImageTileKey::Frame(params);
        let mut records = super::FrameRecords::default();
        records.push_painted_image(visible_key);
        let mut pinned_records = super::FrameRecords::default();
        pinned_records.push_painted_image(key);

        for lookup_fails in [false, true] {
            atlas.insert_image_on_texture(params, 1).unwrap();
            atlas.lookup_fails.set(lookup_fails);

            cache.request_drop(&image, &atlas, &[key], &records);
            assert!(atlas.contains(&params.into()));
            cache.request_drop(&image, &atlas, &[visible_key], &pinned_records);
            assert!(atlas.contains(&params.into()));

            cache.request_drop(&image, &atlas, &[visible_key], &records);
            assert!(!atlas.contains(&params.into()));
        }
        assert_eq!(atlas.removals.get(), 2);
    }

    #[test]
    fn a_drop_reaches_each_atlas_and_waits_for_the_last_paint() {
        let image = make_test_render_image(1, 8, 8);
        let params = crate::RenderImageParams {
            image_id: image.id,
            frame_index: 0,
        };
        let key = super::ImageTileKey::Frame(params);
        let records = super::FrameRecords::default();
        let make_cache = || {
            let atlas = FixedTextureBytesAtlas::new(1024);
            let mut cache = super::WindowImageAtlasCache::new(4096);
            let tile = atlas.insert_image_on_texture(params, 0).unwrap();
            cache.record_tile(&image, key, params, &atlas, tile);
            cache.reap_dropped_images(&atlas, &[], &records);
            assert!(atlas.contains(&params.into()));
            (cache, atlas)
        };
        let (mut first, first_atlas) = make_cache();
        let (mut second, second_atlas) = make_cache();

        drop(image);
        first.reap_dropped_images(&first_atlas, &[key], &records);
        second.reap_dropped_images(&second_atlas, &[], &records);
        assert!(first_atlas.contains(&params.into()));
        assert!(!second_atlas.contains(&params.into()));

        first.reap_dropped_images(&first_atlas, &[], &records);
        assert!(!first_atlas.contains(&params.into()));
    }

    #[test]
    fn an_unwrapped_image_loses_its_inactive_tile_on_the_next_frame() {
        let atlas = FixedTextureBytesAtlas::new(1024);
        let mut cache = super::WindowImageAtlasCache::new(4096);
        let image = make_test_render_image(1, 8, 8);
        let params = crate::RenderImageParams {
            image_id: image.id,
            frame_index: 0,
        };
        let key = super::ImageTileKey::Frame(params);
        let tile = atlas.insert_image_on_texture(params, 0).unwrap();
        cache.record_tile(&image, key, params, &atlas, tile);
        cache.finish_frame(&atlas, &[key]);

        // Unwrapping invalidates the weak reference without dropping the image.
        let image = Arc::try_unwrap(image).unwrap();
        cache.finish_frame(&atlas, &[]);
        assert!(!atlas.contains(&params.into()));
        drop(image);
    }

    #[test]
    fn duplicate_paints_do_not_hide_an_expired_image_on_the_same_texture() {
        let atlas = FixedTextureBytesAtlas::new(4096);
        let mut cache = super::WindowImageAtlasCache::new(4096);
        let visible = make_test_render_image(1, 8, 8);
        let hidden = make_test_render_image(1, 8, 8);
        let a = atlas.record(&mut cache, &visible, 0);
        let b = atlas.record(&mut cache, &hidden, 0);
        cache.finish_frame(&atlas, &[a, b]);
        cache.finish_frame(&atlas, &[a, a]);
        assert_eq!(cache.resident_tiles.len(), 2);

        let hidden = Arc::try_unwrap(hidden).unwrap();
        cache.finish_frame(&atlas, &[a, a]);
        assert!(cache.resident_tiles.contains_key(&a));
        assert!(!cache.resident_tiles.contains_key(&b));
        assert_eq!(atlas.keys.borrow().len(), 1);
        drop(hidden);
    }

    #[test]
    fn dropping_an_animation_releases_its_weak_reference_with_the_last_tile() {
        let atlas = FixedTextureBytesAtlas::new(1024);
        let mut cache = super::WindowImageAtlasCache::new(4096);
        let image = make_test_render_image(2, 8, 8);
        let keys = [0, 1].map(|frame_index| {
            let params = crate::RenderImageParams {
                image_id: image.id,
                frame_index,
            };
            let tile = atlas.insert_image_on_texture(params, 0).unwrap();
            let key = super::ImageTileKey::Frame(params);
            cache.record_tile(&image, key, params, &atlas, tile);
            key
        });

        let records = super::FrameRecords::default();
        cache.request_drop(&image, &atlas, &keys[..1], &records);
        assert!(cache.resident_tiles.contains_key(&keys[0]));
        assert!(!cache.resident_tiles.contains_key(&keys[1]));
        assert_eq!(Arc::weak_count(&image), 1);

        cache.request_drop(&image, &atlas, &[], &records);
        assert!(cache.resident_tiles.is_empty());
        assert_eq!(Arc::weak_count(&image), 0);
    }

    #[test]
    fn test_inactive_budget_accounts_for_retained_texture_bytes() {
        const TEXTURE_BYTES: usize = 4 * 1024 * 1024;
        let atlas = FixedTextureBytesAtlas::new(TEXTURE_BYTES);
        let mut cache = super::WindowImageAtlasCache::new(TEXTURE_BYTES);

        let image_a = make_test_render_image(1, 8, 8);
        let image_b = make_test_render_image(1, 8, 8);
        let params_a = crate::RenderImageParams {
            image_id: image_a.id,
            frame_index: 0,
        };
        let params_b = crate::RenderImageParams {
            image_id: image_b.id,
            frame_index: 0,
        };

        let tile_a = atlas
            .insert_image_on_texture(params_a, 0)
            .expect("tile a inserted");
        let key_a = super::ImageTileKey::Frame(params_a);
        cache.record_tile(&image_a, key_a, params_a, &atlas, tile_a);
        cache.finish_frame(&atlas, &[key_a]);

        let tile_b = atlas
            .insert_image_on_texture(params_b, 1)
            .expect("tile b inserted");
        let key_b = super::ImageTileKey::Frame(params_b);
        cache.record_tile(&image_b, key_b, params_b, &atlas, tile_b);
        cache.finish_frame(&atlas, &[key_b]);

        assert!(atlas.contains(&AtlasKey::from(params_a)));
        assert!(atlas.contains(&AtlasKey::from(params_b)));

        cache.finish_frame(&atlas, &[]);

        assert!(!atlas.contains(&AtlasKey::from(params_a)));
        assert!(atlas.contains(&AtlasKey::from(params_b)));
    }

    #[test]
    fn image_tracking_shrinks_only_after_sustained_low_usage() {
        let capacities = |cache: &super::WindowImageAtlasCache| {
            [
                cache.resident_tiles.capacity(),
                cache.owners.indices.capacity(),
                cache.owners.entries.capacity(),
            ]
        };
        for remaining in [0, 1] {
            let atlas = FixedTextureBytesAtlas::new(1024 * 1024);
            let mut cache = super::WindowImageAtlasCache::new(1024 * 1024);
            let mut images: Vec<_> = (0..4096).map(|_| make_test_render_image(1, 8, 8)).collect();
            let keys: Vec<_> = images
                .iter()
                .map(|image| atlas.record(&mut cache, image, 0))
                .collect();
            cache.finish_frame(&atlas, &keys);
            images.truncate(remaining);
            let visible = &keys[..remaining];
            cache.finish_frame(&atlas, visible);
            assert_eq!(cache.resident_tiles.len(), remaining);
            let retained = capacities(&cache);
            assert!(retained.iter().all(|&slots| slots >= keys.len() / 2));
            for _ in 0..63 {
                cache.finish_frame(&atlas, visible);
            }
            assert_eq!(capacities(&cache), retained);
            cache.finish_frame(&atlas, visible);
            for (before, after) in retained.into_iter().zip(capacities(&cache)) {
                assert!(after < before / 2, "capacity stayed at {after} of {before}");
            }
            if let Some(image) = images.first() {
                assert!(cache.resident_tiles.contains_key(&visible[0]));
                assert_eq!(Arc::weak_count(image), 1);
            }
            drop(images);
            cache.finish_frame(&atlas, &[]);
            assert!(atlas.keys.borrow().is_empty());
        }
    }

    #[test]
    fn mixed_texture_charges_only_inactive_tiles_and_keeps_its_painted_tile() {
        let atlas = FixedTextureBytesAtlas::new(4096);
        let mut cache = super::WindowImageAtlasCache::new(2 * 8 * 8 * 4);
        let images = std::array::from_fn::<_, 3, _>(|_| make_test_render_image(1, 8, 8));
        let [a, b, active] = images
            .each_ref()
            .map(|image| atlas.record(&mut cache, image, 0));
        cache.finish_frame(&atlas, &[a, b, active]);
        cache.finish_frame(&atlas, &[active]);
        assert_eq!(cache.resident_tiles.len(), 3);

        cache.max_inactive_bytes -= 1;
        cache.finish_frame(&atlas, &[active]);
        assert_eq!(cache.resident_tiles.len(), 1);
        assert!(cache.resident_tiles.contains_key(&active));
        assert!(atlas.contains(&AtlasKey::from(cache.resident_tiles[&active].params)));
        assert_eq!(atlas.keys.borrow().len(), 1);
    }

    #[test]
    fn inactive_textures_are_evicted_together_by_their_most_recent_tile() {
        let atlas = FixedTextureBytesAtlas::new(4096);
        let mut cache = super::WindowImageAtlasCache::new(4096 + 8 * 8 * 4);
        let images = std::array::from_fn::<_, 4, _>(|_| make_test_render_image(1, 8, 8));
        let [a, b, c, d] =
            [0, 1, 2, 3].map(|i| atlas.record(&mut cache, &images[i], (i / 2) as u32));
        cache.finish_frame(&atlas, &[a, b, c, d]);
        cache.finish_frame(&atlas, &[b, c, d]);
        cache.finish_frame(&atlas, &[b]);
        assert_eq!(cache.resident_tiles.len(), 4);
        cache.finish_frame(&atlas, &[]);
        assert_eq!(cache.resident_tiles.len(), 2);
        assert!(cache.resident_tiles.contains_key(&a));
        assert!(cache.resident_tiles.contains_key(&b));
        assert_eq!(atlas.keys.borrow().len(), 2);
    }

    #[test]
    fn unavailable_texture_size_falls_back_to_the_inactive_tile_bytes() {
        let atlas = FixedTextureBytesAtlas::new(0);
        let mut cache = super::WindowImageAtlasCache::new(8 * 8 * 4);
        let image = make_test_render_image(1, 8, 8);
        atlas.record(&mut cache, &image, 0);
        cache.finish_frame(&atlas, &[]);
        assert_eq!(cache.resident_tiles.len(), 1);
        cache.max_inactive_bytes -= 1;
        cache.finish_frame(&atlas, &[]);
        assert!(cache.resident_tiles.is_empty());
        assert!(atlas.keys.borrow().is_empty());
    }

    #[test]
    fn test_large_animated_frame_is_charged_for_its_whole_texture() {
        const TEXTURE_BYTES: usize = 4 * 1024 * 1024;
        let atlas = FixedTextureBytesAtlas::new(TEXTURE_BYTES);
        let mut cache = super::WindowImageAtlasCache::new(TEXTURE_BYTES);

        // The frames' own pixels fit the budget, but their two textures don't.
        let image = make_test_render_image(2, 513, 1);
        let params = crate::RenderImageParams {
            image_id: image.id,
            frame_index: 0,
        };
        let mut tile = atlas
            .insert_image_on_texture(params, 0)
            .expect("tile inserted");
        tile.bounds.size = image.size(0);
        let key = super::ImageTileKey::Frame(params);
        cache.record_tile(&image, key, params, &atlas, tile);
        cache.finish_frame(&atlas, &[key]);
        assert!(atlas.contains(&AtlasKey::from(params)));

        cache.finish_frame(&atlas, &[]);
        assert!(!atlas.contains(&AtlasKey::from(params)));
    }

    struct FixedTextureBytesAtlas {
        texture_bytes: usize,
        keys: RefCell<super::FxHashMap<AtlasKey, crate::AtlasTile>>,
        removals: Cell<usize>,
        lookup_fails: Cell<bool>,
    }

    impl FixedTextureBytesAtlas {
        fn record(
            &self,
            cache: &mut super::WindowImageAtlasCache,
            image: &Arc<RenderImage>,
            texture_index: u32,
        ) -> super::ImageTileKey {
            let params = crate::RenderImageParams {
                image_id: image.id,
                frame_index: 0,
            };
            let key = super::ImageTileKey::Frame(params);
            let tile = self.insert_image_on_texture(params, texture_index).unwrap();
            cache.record_tile(image, key, params, self, tile);
            key
        }

        fn new(texture_bytes: usize) -> Self {
            Self {
                texture_bytes,
                keys: RefCell::default(),
                removals: Cell::default(),
                lookup_fails: Cell::default(),
            }
        }

        fn insert_image_on_texture(
            &self,
            params: crate::RenderImageParams,
            texture_index: u32,
        ) -> Option<crate::AtlasTile> {
            let tile = crate::AtlasTile {
                texture_id: crate::AtlasTextureId {
                    index: texture_index,
                    kind: crate::AtlasTextureKind::Polychrome,
                },
                tile_id: crate::TileId(texture_index + 1),
                padding: 0,
                bounds: Bounds {
                    origin: Point::default(),
                    size: size(DevicePixels(8), DevicePixels(8)),
                },
            };
            self.keys.borrow_mut().insert(AtlasKey::from(params), tile);
            Some(tile)
        }
    }

    impl crate::PlatformAtlas for FixedTextureBytesAtlas {
        fn get_or_insert_with<'a>(
            &self,
            key: AtlasKey,
            _build: &mut dyn FnMut() -> anyhow::Result<
                Option<(crate::Size<DevicePixels>, Cow<'a, [u8]>)>,
            >,
        ) -> anyhow::Result<Option<crate::AtlasTile>> {
            anyhow::ensure!(!self.lookup_fails.get(), "Атлас недоступен для поиска");
            Ok(self.keys.borrow().get(&key).copied())
        }

        fn remove(&self, key: &AtlasKey) {
            self.removals.set(self.removals.get() + 1);
            self.keys.borrow_mut().remove(key);
        }

        fn remove_where(&self, predicate: &mut dyn FnMut(&AtlasKey) -> bool) {
            self.keys.borrow_mut().retain(|key, _| !predicate(key));
        }

        fn texture_bytes(&self, texture_id: crate::AtlasTextureId) -> usize {
            let has_tile = self
                .keys
                .borrow()
                .values()
                .any(|tile| tile.texture_id == texture_id);
            if has_tile { self.texture_bytes } else { 0 }
        }

        fn take_glyphs_invalidated(&self) -> bool {
            false
        }

        fn contains(&self, key: &AtlasKey) -> bool {
            self.keys.borrow().contains_key(key)
        }
    }

    struct AtlasTestView {
        image: Option<Arc<RenderImage>>,
        frame_index: Rc<Cell<usize>>,
        cached_child: Option<Entity<CachedImageChild>>,
    }

    impl Render for AtlasTestView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let image = self.image.clone();
            let frame_index = self.frame_index.get();
            div()
                .size(px(64.))
                .when_some(image, |element, image| {
                    element.child(
                        crate::canvas(
                            |_, _, _| {},
                            move |bounds, _, window, _| {
                                window
                                    .paint_image(
                                        bounds,
                                        bounds,
                                        Corners::default(),
                                        image,
                                        frame_index,
                                        false,
                                    )
                                    .unwrap();
                            },
                        )
                        .size(px(64.)),
                    )
                })
                .when_some(self.cached_child.clone(), |element, child| {
                    element.child(child.cached(crate::StyleRefinement::default().size(px(32.))))
                })
        }
    }

    struct CachedImageChild {
        image: Option<Arc<RenderImage>>,
        render_count: Rc<Cell<usize>>,
    }

    impl Render for CachedImageChild {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            self.render_count.set(self.render_count.get() + 1);
            let image = self.image.clone();
            div().size(px(32.)).when_some(image, |element, image| {
                element.child(
                    crate::canvas(
                        |_, _, _| {},
                        move |bounds, _, window, _| {
                            window
                                .paint_image(bounds, bounds, Corners::default(), image, 0, false)
                                .unwrap();
                        },
                    )
                    .size(px(32.)),
                )
            })
        }
    }

    fn make_test_render_image(frame_count: usize, width: u32, height: u32) -> Arc<RenderImage> {
        Arc::new(RenderImage::for_test(frame_count, width, height))
    }

    #[gpui::test]
    fn evicting_unused_sprites_invalidates_l1_before_resolve_glyph_and_resolve_run(
        cx: &mut TestAppContext,
    ) {
        use std::sync::atomic::Ordering;

        struct Empty;
        impl Render for Empty {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
            }
        }

        let platform =
            Arc::new(crate::text_system::font_resolution_tests::CountingTextSystem::new(1));
        let mut test_cx =
            TestAppContext::build_with_text_system(cx.dispatcher.clone(), None, platform.clone());
        let (_, cx) = test_cx.add_window_view(|_, _| Empty);

        cx.update(|window, cx| {
            window.draw(cx).clear(cx);

            let mask = Bounds::new(Point::default(), size(ScaledPixels(64.), ScaledPixels(64.)));
            let run = super::super::PreparedGlyphRun {
                content_mask: crate::ContentMask { bounds: mask },
                color: crate::black(),
                params: RenderGlyphParams {
                    font_id: FontId(1),
                    glyph_id: GlyphId(0),
                    font_size: px(16.),
                    subpixel_variant: Point::default(),
                    scale_factor: 1.0,
                    is_emoji: false,
                    subpixel_rendering: false,
                    dilation: 0,
                },
            };

            let mut painted = Vec::new();
            window
                .glyph_cache
                .resolve_run(
                    &run,
                    [(point(px(2.), px(10.)), GlyphId(42))],
                    &window.text_system,
                    window.sprite_atlas.as_ref(),
                    |bounds, tile| painted.push((bounds, tile)),
                )
                .unwrap();
            assert_eq!(painted.len(), 1);
            let evicted_tile = painted[0].1;
            assert_eq!(window.glyph_cache.entries.len(), 1);
            assert_eq!(platform.rasterize_calls.load(Ordering::SeqCst), 1);

            // Evict the glyph because it is not present in the rendered scene.
            window.glyph_cache.added_tile_bytes = window.glyph_cache.max_added_tile_bytes + 1;
            window.evict_unused_sprites();
            assert!(window.glyph_cache.entries.is_empty());

            // Resolve one new glyph via `resolve_glyph`, restoring `entries.len() == 1`.
            let new_params = RenderGlyphParams {
                glyph_id: GlyphId(44),
                ..run.params
            };
            let resolved = window
                .glyph_cache
                .resolve_glyph(
                    new_params,
                    point(ScaledPixels(16.), ScaledPixels(10.)),
                    mask,
                    &window.text_system,
                    window.sprite_atlas.as_ref(),
                )
                .unwrap();
            assert!(resolved.is_some());
            assert_eq!(window.glyph_cache.entries.len(), 1);
            assert_eq!(platform.rasterize_calls.load(Ordering::SeqCst), 2);

            // Painting the evicted glyph via `resolve_run` must miss L1 and re-rasterize.
            painted.clear();
            window
                .glyph_cache
                .resolve_run(
                    &run,
                    [(point(px(2.), px(10.)), GlyphId(42))],
                    &window.text_system,
                    window.sprite_atlas.as_ref(),
                    |bounds, tile| painted.push((bounds, tile)),
                )
                .unwrap();
            assert_eq!(painted.len(), 1);
            assert_ne!(painted[0].1.tile_id, evicted_tile.tile_id);
            assert_eq!(platform.rasterize_calls.load(Ordering::SeqCst), 3);
            assert_eq!(window.glyph_cache.entries.len(), 2);
        });
        test_cx.quit();
    }
}
