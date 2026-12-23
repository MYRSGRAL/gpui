use crate::{Bounds, DevicePixels};

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[repr(C)]
#[expect(missing_docs)]
pub struct AtlasTile {
    /// The texture this tile belongs to.
    pub texture_id: AtlasTextureId,
    /// The unique ID of this tile within its texture.
    pub tile_id: TileId,
    /// Padding around the tile content in pixels.
    pub padding: u32,
    /// The bounds of this tile within the texture.
    pub bounds: Bounds<DevicePixels>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C)]
#[expect(missing_docs)]
pub struct AtlasTextureId {
    // We use u32 instead of usize for Metal Shader Language compatibility
    /// The index of this texture in the atlas.
    pub index: u32,
    /// The kind of content stored in this texture.
    pub kind: AtlasTextureKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C)]
#[expect(missing_docs)]
pub enum AtlasTextureKind {
    Monochrome = 0,
    Polychrome = 1,
    Subpixel = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(C)]
#[expect(missing_docs)]
pub struct TileId(pub u32);

impl From<etagere::AllocId> for TileId {
    fn from(id: etagere::AllocId) -> Self {
        Self(id.serialize())
    }
}

impl From<TileId> for etagere::AllocId {
    fn from(id: TileId) -> Self {
        Self::deserialize(id.0)
    }
}

/// How many written tiles are worth telling apart from an atlas that changed everywhere.
const MAX_TRACKED_TILES: usize = 64;

/// The parts of a sprite atlas whose pixels may differ from the last drawn frame.
#[derive(Debug)]
pub enum AtlasChanges {
    /// The written parts of each texture, or `None` for all of it.
    Tiles(Vec<(AtlasTextureId, Option<Bounds<DevicePixels>>)>),
    /// Any tile may have changed.
    Everything,
}

impl Default for AtlasChanges {
    fn default() -> Self {
        Self::Tiles(Vec::new())
    }
}

impl AtlasChanges {
    /// Whether every tile still has the same pixels.
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Tiles(tiles) => tiles.is_empty(),
            Self::Everything => false,
        }
    }

    /// Whether the pixels of `tile` may have changed.
    pub fn touches(&self, tile: &AtlasTile) -> bool {
        match self {
            Self::Tiles(tiles) => tiles.iter().any(|(texture, written)| {
                *texture == tile.texture_id
                    && written.is_none_or(|written| written.intersects(&tile.bounds))
            }),
            Self::Everything => true,
        }
    }

    /// Для многократных проверок в одном кадре строит индекс по одной оси.
    pub(crate) fn tile_filter(
        &self,
        sprite_count: usize,
    ) -> Option<impl Fn(&AtlasTile) -> bool + '_> {
        use crate::{Along, Axis, point};

        // На коротких списках дешевле обойти записи в исходном порядке.
        const MIN_WRITES: usize = 8;
        let Self::Tiles(writes) = self else {
            return None;
        };
        if !(MIN_WRITES..=MAX_TRACKED_TILES).contains(&writes.len()) || sprite_count < writes.len()
        {
            return None;
        }

        let mut index = smallvec::SmallVec::<[_; MAX_TRACKED_TILES]>::new();
        let mut min = point(i32::MAX, i32::MAX);
        let mut max = point(i32::MIN, i32::MIN);
        for (texture, written) in writes {
            // При изменении целой текстуры нужна обычная проверка по её идентификатору.
            let bounds = written.as_ref()?;
            let origin = bounds.origin.map(|p| p.0);
            min = min.min(&origin);
            max = max.max(&origin);
            index.push((0i64, *texture, bounds));
        }
        // Выбираем ось, по которой начала записей разнесены дальше.
        let axis = if max.y.abs_diff(min.y) > max.x.abs_diff(min.x) {
            Axis::Vertical
        } else {
            Axis::Horizontal
        };
        index.sort_unstable_by_key(|(_, _, bounds)| bounds.origin.along(axis));
        // Конец префикса монотонен даже при вложенных прямоугольниках.
        let mut end = i64::MIN;
        for (prefix_end, _, bounds) in &mut index {
            let start = i64::from(bounds.origin.along(axis).0);
            end = end.max(start + i64::from(bounds.size.along(axis).0));
            *prefix_end = end;
        }

        Some(move |tile: &AtlasTile| {
            let start = i64::from(tile.bounds.origin.along(axis).0);
            let end = start + i64::from(tile.bounds.size.along(axis).0);
            let first = index.partition_point(|(prefix_end, _, _)| *prefix_end <= start);
            index[first..]
                .iter()
                .take_while(|(_, _, bounds)| i64::from(bounds.origin.along(axis).0) < end)
                .any(|(_, texture, bounds)| {
                    *texture == tile.texture_id && bounds.intersects(&tile.bounds)
                })
        })
    }

    /// Records that `bounds` of `texture` were written.
    pub fn add(&mut self, texture: AtlasTextureId, bounds: Bounds<DevicePixels>) {
        self.push(texture, Some(bounds));
    }

    /// Records that `texture` was created or released.
    pub fn add_texture(&mut self, texture: AtlasTextureId) {
        self.push(texture, None);
    }

    fn push(&mut self, texture: AtlasTextureId, bounds: Option<Bounds<DevicePixels>>) {
        match self {
            Self::Tiles(tiles) if tiles.len() < MAX_TRACKED_TILES => tiles.push((texture, bounds)),
            Self::Tiles(_) | Self::Everything => *self = Self::Everything,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AtlasChanges, AtlasTextureId, AtlasTextureKind, AtlasTile, Bounds, DevicePixels, TileId,
    };
    use crate::{point, size};

    #[test]
    fn tile_filter_matches_individual_queries() {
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
}
