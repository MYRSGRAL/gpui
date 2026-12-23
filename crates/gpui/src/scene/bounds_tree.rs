use crate::{
    Bounds, ScaledPixels,
    scene::{BufferRetention, PaintCustom, PrimitiveKind, Quad, shrink_vec},
};
use gpui_util::canonical_float_bits;
use smallvec::SmallVec;
use std::cmp::{self, Ordering};

/// Maximum entries per page. Eight lanes of each coordinate fit in two 16-byte
/// aligned vectors for 32-bit coordinates.
const PAGE_CAPACITY: usize = 8;

/// When a full page receives a ninth entry, this many entries stay in the
/// original page and the rest move to a new sibling page.
const SPLIT_LEFT_LEN: usize = 4;

/// Bounds are stored in separate trees by size relative to everything inserted
/// so far, so that large bounds don't inflate the pages holding small ones.
const TIER_COUNT: usize = 3;
const LARGE_TIER_MIN_FRACTION: f32 = 0.25;
const MEDIUM_TIER_MIN_FRACTION: f32 = 0.0625;

/// How many pages of a [`PaintOrderIndex`] a query may visit on average before
/// the size tiers replace it.
const MAX_PAINT_ORDER_VISITS: usize = 8;

/// Enough levels of a [`PaintOrderIndex`] for more bounds than fit in memory.
const MAX_PAINT_ORDER_LEVELS: usize = 16;

/// Maps between `f32` bits and integers ordered exactly like
/// [`f32::total_cmp`]. The mapping is its own inverse.
///
/// As `i32`, negative floats already sort below non-negative ones, but in
/// reverse order; flipping their low 31 bits corrects that.
#[inline]
fn total_order_bits(bits: i32) -> i32 {
    bits ^ (((bits >> 31) as u32 >> 1) as i32)
}

#[inline]
fn encode_scaled_pixels(value: ScaledPixels) -> i32 {
    // Match ScaledPixels::cmp so edges at -0.0 and 0.0 touch rather than overlap.
    total_order_bits(canonical_float_bits(value.0) as i32)
}

#[inline]
fn decode_scaled_pixels(key: i32) -> f32 {
    f32::from_bits(total_order_bits(key) as u32)
}

fn clamped_extent(min: f32, max: f32) -> f32 {
    let extent = max - min;
    if extent > 0.0 { extent } else { 0.0 }
}

/// The approximate length from `min` to `max`, or zero if `max` isn't greater.
/// Only used to decide where bounds are stored.
fn heuristic_extent(min: i32, max: i32) -> f32 {
    clamped_extent(decode_scaled_pixels(min), decode_scaled_pixels(max))
}

/// The approximate midpoint of `min` and `max`. Only used to decide where
/// bounds are stored.
fn heuristic_center(min: i32, max: i32) -> f32 {
    decode_scaled_pixels(min) * 0.5 + decode_scaled_pixels(max) * 0.5
}

/// A spatial tree optimized for finding the maximum key among intersecting bounds.
///
/// This is specifically designed for assigning z-order to overlapping UI elements.
/// Each bounds has an ordering and a kind; bounds sharing an ordering are drawn in
/// the order of their kinds.
///
/// Bounds go to a [`PaintOrderIndex`], which is cheap to fill. If queries have to
/// visit many of its pages, a paged R-tree replaces it for the rest of the frame.
///
/// Every page of the R-tree stores its entries' bounds in structure-of-arrays lanes along with
/// their keys sorted ascending, so searches can scan from the highest key down and
/// stop as soon as no remaining entry can improve on the best match. Within each
/// size tier, all leaf pages are at the same depth.
///
/// Bounds that can never affect a future query result are not stored: a new
/// bounds contained in an intersecting bounds with an equal or greater key is
/// dropped, and in the R-tree a stored bounds contained in a new bounds with an
/// equal or greater key is overwritten by it.
///
/// Tiers, split axes and subtree choice only affect speed, never orderings.
/// Search pruning requires each internal slot's key to equal its child's
/// maximum key exactly, though its bounds may be looser.
#[derive(Debug, Default)]
pub(super) struct BoundsTree {
    /// Before an overlap can affect ordering, keep just the bounds of the
    /// initial run. Short runs in mixed scenes stay inline.
    pending: SmallVec<[Bounds<ScaledPixels>; 2]>,
    pending_kind: PrimitiveKind,
    /// The next expected bounds once a second pass over the same geometry starts.
    next_repeat: Option<usize>,
    paint_order: PaintOrderIndex,
    /// Whether the bounds are in `tiers` and not in `paint_order`.
    uses_tiers: bool,
    /// From largest to smallest bounds.
    tiers: [PageTree; TIER_COUNT],
    /// The union of every bounds in `tiers`.
    scene_bounds: Option<NodeBounds>,
    /// The bounds and key of a stored bounds with the greatest key, which answers
    /// any query that intersects it without searching.
    max_leaf: Option<(NodeBounds, Key)>,
    /// Reusable stack of the internal pages and slots visited while inserting.
    insert_path: Vec<PathStep>,
    /// Internal pages with intersecting children still to visit.
    search_stack: Vec<(usize, u8)>,
    frame_peak_insert_path: usize,
    frame_peak_search_stack: usize,
    insert_path_retention: BufferRetention,
    search_stack_retention: BufferRetention,
}

#[derive(Debug, Default)]
struct PageTree {
    leaf_pages: Vec<LeafPage>,
    internal_pages: Vec<InternalPage>,
    leaf_retention: BufferRetention,
    internal_retention: BufferRetention,
    root: Option<NodeId>,
    /// The union of every bounds in this tree, valid when `root` is set.
    root_bounds: NodeBounds,
    /// The greatest key in this tree, valid when `root` is set.
    root_max_key: Key,
}

/// The ordering of a bounds in the high bits, then its kind, which orders the
/// bounds that share an ordering.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Key(u64);

impl Key {
    /// Orderings start at 1, so this compares below every stored key.
    const MIN: Key = Key(0);

    fn new(ordering: u32, kind: PrimitiveKind) -> Self {
        debug_assert!(
            (kind as u64) < 1 << 8,
            "{kind:?} doesn't fit in the kind bits"
        );
        Self((u64::from(ordering) << 8) | kind as u64)
    }

    fn ordering(self) -> u32 {
        (self.0 >> 8) as u32
    }
}

/// Identifies a leaf page or an internal page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct NodeId(u32);

enum PageIndex {
    Leaf(usize),
    Internal(usize),
}

impl NodeId {
    const LEAF_PAGE_BIT: u32 = 1 << 31;

    fn leaf_page(index: usize) -> Self {
        debug_assert!(
            index < Self::LEAF_PAGE_BIT as usize,
            "page index {index} collides with the leaf page bit"
        );
        Self(index as u32 | Self::LEAF_PAGE_BIT)
    }

    fn internal_page(index: usize) -> Self {
        debug_assert!(
            index < Self::LEAF_PAGE_BIT as usize,
            "page index {index} collides with the leaf page bit"
        );
        Self(index as u32)
    }

    fn is_leaf_page(self) -> bool {
        self.0 & Self::LEAF_PAGE_BIT != 0
    }

    fn index(self) -> usize {
        (self.0 & !Self::LEAF_PAGE_BIT) as usize
    }

    fn page_index(self) -> PageIndex {
        if self.is_leaf_page() {
            PageIndex::Leaf(self.index())
        } else {
            PageIndex::Internal(self.index())
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct PathStep {
    page_index: usize,
    slot: usize,
}

/// Bounds stored as encoded corners.
///
/// Coordinates are encoded by [`encode_scaled_pixels`] so comparisons match
/// `ScaledPixels`'s `Ord`. Empty bounds are skipped before insertion, and
/// corners are not reordered, so `intersects` agrees with [`Bounds::intersects`]
/// for every non-empty input.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct NodeBounds {
    min_x: i32,
    min_y: i32,
    max_x: i32,
    max_y: i32,
}

impl NodeBounds {
    fn from_bounds(bounds: &Bounds<ScaledPixels>) -> Self {
        let max_x = bounds.origin.x + bounds.size.width;
        let max_y = bounds.origin.y + bounds.size.height;
        Self {
            min_x: encode_scaled_pixels(bounds.origin.x),
            min_y: encode_scaled_pixels(bounds.origin.y),
            max_x: encode_scaled_pixels(max_x),
            max_y: encode_scaled_pixels(max_y),
        }
    }

    fn heuristic_half_perimeter(&self) -> f32 {
        heuristic_extent(self.min_x, self.max_x) + heuristic_extent(self.min_y, self.max_y)
    }

    #[inline]
    fn intersects(&self, other: &Self) -> bool {
        self.min_x < other.max_x
            && self.max_x > other.min_x
            && self.min_y < other.max_y
            && self.max_y > other.min_y
    }

    /// Whenever this holds, every bounds that intersects `inner` also intersects
    /// `self`, regardless of the sign of either size.
    #[inline]
    fn contains(&self, inner: &Self) -> bool {
        self.min_x <= inner.min_x
            && inner.max_x <= self.max_x
            && self.min_y <= inner.min_y
            && inner.max_y <= self.max_y
    }

    #[inline]
    fn union(&self, other: &Self) -> Self {
        Self {
            min_x: self.min_x.min(other.min_x),
            min_y: self.min_y.min(other.min_y),
            max_x: self.max_x.max(other.max_x),
            max_y: self.max_y.max(other.max_y),
        }
    }
}

#[derive(Clone, Debug)]
#[repr(C, align(16))]
struct BoundsLanes {
    min_x: [i32; PAGE_CAPACITY],
    min_y: [i32; PAGE_CAPACITY],
    max_x: [i32; PAGE_CAPACITY],
    max_y: [i32; PAGE_CAPACITY],
}

impl BoundsLanes {
    fn new() -> Self {
        Self {
            min_x: [0; PAGE_CAPACITY],
            min_y: [0; PAGE_CAPACITY],
            max_x: [0; PAGE_CAPACITY],
            max_y: [0; PAGE_CAPACITY],
        }
    }

    fn get(&self, slot: usize) -> NodeBounds {
        NodeBounds {
            min_x: self.min_x[slot],
            min_y: self.min_y[slot],
            max_x: self.max_x[slot],
            max_y: self.max_y[slot],
        }
    }

    fn set(&mut self, slot: usize, bounds: NodeBounds) {
        self.min_x[slot] = bounds.min_x;
        self.min_y[slot] = bounds.min_y;
        self.max_x[slot] = bounds.max_x;
        self.max_y[slot] = bounds.max_y;
    }

    fn swap(&mut self, a: usize, b: usize) {
        self.min_x.swap(a, b);
        self.min_y.swap(a, b);
        self.max_x.swap(a, b);
        self.max_y.swap(a, b);
    }

    /// Returns a bit per slot, including unused slots, set when the slot
    /// intersects `query`.
    #[inline(always)]
    fn intersection_mask(&self, query: &NodeBounds) -> u8 {
        let mut mask = 0u8;
        // Non-short-circuiting `&` keeps this loop branch-free so it can be
        // vectorized across all lanes.
        for slot in 0..PAGE_CAPACITY {
            let hit = (self.min_x[slot] < query.max_x)
                & (self.max_x[slot] > query.min_x)
                & (self.min_y[slot] < query.max_y)
                & (self.max_y[slot] > query.min_y);
            mask |= (hit as u8) << slot;
        }
        mask
    }

    #[inline(always)]
    fn slot_contains(&self, slot: usize, inner: &NodeBounds) -> bool {
        self.min_x[slot] <= inner.min_x
            && inner.max_x <= self.max_x[slot]
            && self.min_y[slot] <= inner.min_y
            && inner.max_y <= self.max_y[slot]
    }
}

/// An entry being moved into a page.
#[derive(Clone, Copy, Debug)]
struct Entry<Child> {
    bounds: NodeBounds,
    key: Key,
    child: Child,
}

/// Up to [`PAGE_CAPACITY`] entries, sorted ascending by key.
///
/// Never empty, since splits leave entries on both sides and nothing is removed.
///
/// In a leaf page, each entry is a stored bounds and its key. In an internal
/// page, each entry is a child page with the union of its bounds and its
/// maximum key.
#[derive(Clone, Debug)]
struct Page<Child> {
    lanes: BoundsLanes,
    keys: [Key; PAGE_CAPACITY],
    children: [Child; PAGE_CAPACITY],
    len: u8,
}

type LeafPage = Page<()>;
type InternalPage = Page<NodeId>;

impl<Child: Copy + Default> Page<Child> {
    fn new() -> Self {
        Self {
            lanes: BoundsLanes::new(),
            keys: [Key::MIN; PAGE_CAPACITY],
            children: [Child::default(); PAGE_CAPACITY],
            len: 0,
        }
    }

    fn len(&self) -> usize {
        self.len as usize
    }

    fn is_full(&self) -> bool {
        self.len() == PAGE_CAPACITY
    }

    fn max_key(&self) -> Key {
        self.keys[self.len() - 1]
    }

    /// Bits of the slots that `query` intersects, excluding unused slots.
    #[inline(always)]
    fn intersection_mask(&self, query: &NodeBounds) -> u8 {
        let used_slots = ((1u16 << self.len) - 1) as u8;
        self.lanes.intersection_mask(query) & used_slots
    }

    fn entry(&self, slot: usize) -> Entry<Child> {
        Entry {
            bounds: self.lanes.get(slot),
            key: self.keys[slot],
            child: self.children[slot],
        }
    }

    fn bounds(&self) -> NodeBounds {
        let mut bounds = self.lanes.get(0);
        for slot in 1..self.len() {
            bounds = bounds.union(&self.lanes.get(slot));
        }
        bounds
    }

    fn swap_slots(&mut self, a: usize, b: usize) {
        self.lanes.swap(a, b);
        self.keys.swap(a, b);
        self.children.swap(a, b);
    }

    fn restore_key_order(&mut self, mut slot: usize) {
        while slot > 0 && self.keys[slot - 1] > self.keys[slot] {
            self.swap_slots(slot - 1, slot);
            slot -= 1;
        }
        while slot + 1 < self.len() && self.keys[slot + 1] < self.keys[slot] {
            self.swap_slots(slot, slot + 1);
            slot += 1;
        }
    }

    fn update_slot(&mut self, slot: usize, bounds: NodeBounds, key: Key) {
        self.lanes.set(slot, bounds);
        self.keys[slot] = key;
        self.restore_key_order(slot);
    }

    fn push(&mut self, entry: Entry<Child>) {
        debug_assert!(!self.is_full());
        let slot = self.len();
        self.lanes.set(slot, entry.bounds);
        self.keys[slot] = entry.key;
        self.children[slot] = entry.child;
        self.len += 1;
        self.restore_key_order(slot);
    }

    /// Splits this full page and `extra` along the longer axis of their union,
    /// keeping [`SPLIT_LEFT_LEN`] entries here and returning the rest as a new page.
    fn split(&mut self, extra: Entry<Child>) -> Self {
        debug_assert!(self.is_full());
        let mut entries: [Entry<Child>; PAGE_CAPACITY + 1] = std::array::from_fn(|slot| {
            if slot < PAGE_CAPACITY {
                self.entry(slot)
            } else {
                extra
            }
        });

        let mut union = entries[0].bounds;
        for entry in &entries[1..] {
            union = union.union(&entry.bounds);
        }
        let width = heuristic_extent(union.min_x, union.max_x);
        let height = heuristic_extent(union.min_y, union.max_y);
        let split_along_x = height.partial_cmp(&width) != Some(Ordering::Greater);
        let mut centers: [f32; PAGE_CAPACITY + 1] = std::array::from_fn(|slot| {
            let bounds = &entries[slot].bounds;
            if split_along_x {
                heuristic_center(bounds.min_x, bounds.max_x)
            } else {
                heuristic_center(bounds.min_y, bounds.max_y)
            }
        });

        // Insertion sort with `total_cmp` handles NaN centers without panicking.
        for start in 1..entries.len() {
            let mut slot = start;
            while slot > 0 && centers[slot - 1].total_cmp(&centers[slot]) == Ordering::Greater {
                centers.swap(slot - 1, slot);
                entries.swap(slot - 1, slot);
                slot -= 1;
            }
        }

        let mut entries = entries.into_iter();
        self.len = 0;
        for entry in entries.by_ref().take(SPLIT_LEFT_LEN) {
            self.push(entry);
        }
        let mut sibling = Self::new();
        for entry in entries {
            sibling.push(entry);
        }
        sibling
    }
}

impl LeafPage {
    /// Finds a stored bounds that `bounds` with `key` makes redundant.
    ///
    /// Best effort: other pages aren't checked and only the first match is
    /// replaced, so redundant bounds can remain.
    fn subsumed_slot(&self, bounds: &NodeBounds, key: Key) -> Option<usize> {
        let mut mask = 0u8;
        for slot in 0..PAGE_CAPACITY {
            let hit = (bounds.min_x <= self.lanes.min_x[slot])
                & (self.lanes.max_x[slot] <= bounds.max_x)
                & (bounds.min_y <= self.lanes.min_y[slot])
                & (self.lanes.max_y[slot] <= bounds.max_y);
            mask |= (hit as u8) << slot;
        }
        // Slots ascend by key. If the first contained entry is too new,
        // all later matches are too, and unused slots follow the live ones.
        let slot = mask.trailing_zeros() as usize;
        (slot < self.len() && self.keys[slot] <= key).then_some(slot)
    }

    #[inline(always)]
    fn scan(&self, tier: usize, page_index: usize, query: &NodeBounds, best: &mut SearchResult) {
        debug_assert!(self.max_key() > best.key);
        let mask = self.intersection_mask(query);
        if mask == 0 {
            return;
        }
        // Keys ascend with slots, so the highest set bit has the greatest key.
        let slot = highest_slot(mask);
        if self.keys[slot] > best.key {
            best.key = self.keys[slot];
            best.location = Some(WinnerLocation::Leaf {
                tier,
                page_index,
                slot,
            });
        }
    }
}

impl InternalPage {
    fn choose_subtree(&self, bounds: &NodeBounds) -> usize {
        let lanes = &self.lanes;
        let half_perimeters: [f32; PAGE_CAPACITY] = std::array::from_fn(|slot| {
            heuristic_extent(lanes.min_x[slot], lanes.max_x[slot])
                + heuristic_extent(lanes.min_y[slot], lanes.max_y[slot])
        });
        let enlargements: [f32; PAGE_CAPACITY] = std::array::from_fn(|slot| {
            let union_width = heuristic_extent(
                lanes.min_x[slot].min(bounds.min_x),
                lanes.max_x[slot].max(bounds.max_x),
            );
            let union_height = heuristic_extent(
                lanes.min_y[slot].min(bounds.min_y),
                lanes.max_y[slot].max(bounds.max_y),
            );
            union_width + union_height - half_perimeters[slot]
        });

        let mut best_slot = 0;
        for slot in 1..self.len() {
            let is_better = match enlargements[slot].partial_cmp(&enlargements[best_slot]) {
                Some(Ordering::Less) => true,
                Some(Ordering::Equal) => half_perimeters[slot] < half_perimeters[best_slot],
                _ => false,
            };
            if is_better {
                best_slot = slot;
            }
        }
        best_slot
    }
}

#[inline(always)]
fn highest_slot(mask: u8) -> usize {
    debug_assert_ne!(mask, 0, "callers skip pages with no intersecting slots");
    7 - mask.leading_zeros() as usize
}

/// Where the bounds with the greatest intersecting key is stored.
#[derive(Clone, Copy, Debug)]
enum WinnerLocation {
    MaxLeaf,
    Backdrop,
    PaintOrder {
        page_index: usize,
        slot: usize,
    },
    Leaf {
        tier: usize,
        page_index: usize,
        slot: usize,
    },
}

struct SearchResult {
    key: Key,
    location: Option<WinnerLocation>,
}

/// Bounds in the order they were painted, eight to a page, below pages that hold
/// the union and the greatest key of eight pages each.
///
/// Elements that are painted one after the other are usually close to each other,
/// so the pages are compact without choosing a place for each bounds.
#[derive(Debug, Default)]
struct PaintOrderIndex {
    /// A bounds that is kept out of the pages, until one that contains it takes
    /// its place. This is usually the background of the window, which would
    /// otherwise make every query visit its page.
    backdrop: Option<(NodeBounds, Key)>,
    /// The pages of single bounds, then each level above, up to a single page.
    levels: Vec<PaintOrderLevel>,
    /// The number of bounds in the pages.
    len: usize,
    /// How many pages the queries visited.
    visits: usize,
}

#[derive(Debug, Default)]
struct PaintOrderLevel {
    pages: Vec<PaintOrderPage>,
    retention: BufferRetention,
}

/// Unlike in a [`Page`], the keys aren't sorted.
#[derive(Debug)]
struct PaintOrderPage {
    lanes: BoundsLanes,
    keys: [Key; PAGE_CAPACITY],
}

impl PaintOrderPage {
    /// A page whose slots intersect nothing.
    fn new() -> Self {
        Self {
            lanes: BoundsLanes {
                min_x: [i32::MAX; PAGE_CAPACITY],
                min_y: [i32::MAX; PAGE_CAPACITY],
                max_x: [i32::MIN; PAGE_CAPACITY],
                max_y: [i32::MIN; PAGE_CAPACITY],
            },
            keys: [Key::MIN; PAGE_CAPACITY],
        }
    }

    fn include(&mut self, slot: usize, bounds: &NodeBounds, key: Key) {
        self.lanes.set(slot, self.lanes.get(slot).union(bounds));
        self.keys[slot] = self.keys[slot].max(key);
    }
}

impl PaintOrderIndex {
    fn clear(&mut self) {
        for PaintOrderLevel { pages, retention } in &mut self.levels {
            let used = pages.len();
            pages.clear();
            shrink_vec(pages, retention, used);
        }
        self.backdrop = None;
        self.len = 0;
        self.visits = 0;
    }

    #[cfg(test)]
    fn allocated_bytes(&self) -> usize {
        self.levels
            .iter()
            .map(|level| level.pages.capacity() * size_of::<PaintOrderPage>())
            .sum()
    }

    fn is_scattered(&self) -> bool {
        self.visits > (self.len + PAGE_CAPACITY) * MAX_PAINT_ORDER_VISITS
    }

    fn push(&mut self, bounds: NodeBounds, key: Key) {
        // Every query that intersects the old backdrop also intersects a bounds
        // that contains it, and that has a key at least as great.
        if self
            .backdrop
            .as_ref()
            .is_none_or(|(backdrop, max_key)| bounds.contains(backdrop) && key >= *max_key)
        {
            self.backdrop = Some((bounds, key));
            return;
        }

        let mut index = self.len;
        self.len += 1;
        for depth in 0.. {
            if depth == self.levels.len() {
                self.levels.push(PaintOrderLevel::default());
            }
            let (below, level) = self.levels.split_at_mut(depth);
            let pages = &mut level[0].pages;
            let slot = index % PAGE_CAPACITY;
            index /= PAGE_CAPACITY;
            if pages.is_empty() {
                let mut page = PaintOrderPage::new();
                // A level starts once the one below has a second page.
                if let Some(first) = below.last().map(|below| &below.pages[0]) {
                    for slot in 0..PAGE_CAPACITY {
                        page.include(0, &first.lanes.get(slot), first.keys[slot]);
                    }
                }
                pages.push(page);
            }
            if index == pages.len() {
                pages.push(PaintOrderPage::new());
            }
            pages[index].include(slot, &bounds, key);
            if pages.len() == 1 {
                return;
            }
        }
    }

    #[inline(always)]
    fn find_max_key(&mut self, query: &NodeBounds, max_key: Key) -> Option<(Key, WinnerLocation)> {
        let mut best_key = Key::MIN;
        let mut winner = None;
        if let Some((backdrop, key)) = &self.backdrop
            && backdrop.intersects(query)
        {
            best_key = *key;
            winner = Some((*key, WinnerLocation::Backdrop));
        }
        let Some(top) = self
            .levels
            .iter()
            .rposition(|level| !level.pages.is_empty())
        else {
            return winner;
        };

        let mut masks = [0u8; MAX_PAINT_ORDER_LEVELS];
        let mut depth = top;
        let mut page_index = 0;
        let mut page = &self.levels[top].pages[0];
        let mut mask = page.lanes.intersection_mask(query);
        self.visits += 1;
        loop {
            while mask == 0 {
                if depth == top {
                    return winner;
                }
                depth += 1;
                page_index /= PAGE_CAPACITY;
                page = &self.levels[depth].pages[page_index];
                mask = masks[depth];
            }
            // The latest bounds are usually on top.
            let slot = highest_slot(mask);
            mask &= !(1 << slot);
            let key = page.keys[slot];
            if key <= best_key {
                continue;
            }
            if depth == 0 {
                best_key = key;
                winner = Some((key, WinnerLocation::PaintOrder { page_index, slot }));
                if key == max_key {
                    return winner;
                }
                continue;
            }
            masks[depth] = mask;
            depth -= 1;
            page_index = page_index * PAGE_CAPACITY + slot;
            page = &self.levels[depth].pages[page_index];
            mask = page.lanes.intersection_mask(query);
            self.visits += 1;
        }
    }
}

/// Области чтения фона. Нужны только на время отсечения.
#[derive(Default)]
pub(super) struct TargetReadIndex {
    tree: PageTree,
    built: bool,
    search_stack: Vec<(usize, u8)>,
}

impl TargetReadIndex {
    pub(super) fn overlaps_before(&mut self, readers: &[PaintCustom], quad: &Quad) -> bool {
        if quad.bounds.is_empty()
            || readers
                .first()
                .is_none_or(|first| first.order >= quad.order)
        {
            return false;
        }

        // PageTree ищет строго больший ключ. Инверсия порядка даёт строго более
        // раннее чтение даже при совпадающем порядке нескольких примитивов.
        if !self.built {
            self.built = true;
            let mut path = Vec::new();
            for custom in readers.iter().filter(|custom| custom.reads_target) {
                if custom.bounds.is_empty() {
                    continue;
                }
                let clipped = custom.bounds.intersect(&custom.content_mask.bounds);
                if clipped.is_empty() {
                    continue;
                }
                let raw = NodeBounds::from_bounds(&custom.bounds);
                let mut bounds = NodeBounds::from_bounds(&clipped);
                // Ограничиваем правый и нижний край исходными границами на случай округления.
                bounds.max_x = bounds.max_x.min(raw.max_x);
                bounds.max_y = bounds.max_y.min(raw.max_y);
                self.tree.insert(
                    bounds,
                    Key::new(!custom.order, PrimitiveKind::Custom),
                    &mut path,
                );
            }
        }
        let mut best = SearchResult {
            key: Key::new(!quad.order, PrimitiveKind::Custom),
            location: None,
        };
        self.tree.search(
            0,
            &NodeBounds::from_bounds(&quad.bounds),
            &mut best,
            &mut self.search_stack,
            &mut 0,
        );
        best.location.is_some()
    }
}

/// A page that split while inserting, described for its parent.
struct Split {
    left: Entry<NodeId>,
    right: Entry<NodeId>,
}

impl PageTree {
    fn clear(&mut self) {
        let leaf_used = self.leaf_pages.len();
        let internal_used = self.internal_pages.len();
        self.leaf_pages.clear();
        self.internal_pages.clear();
        self.root = None;
        shrink_vec(&mut self.leaf_pages, &mut self.leaf_retention, leaf_used);
        shrink_vec(
            &mut self.internal_pages,
            &mut self.internal_retention,
            internal_used,
        );
    }

    #[cfg(test)]
    fn allocated_bytes(&self) -> usize {
        self.leaf_pages.capacity() * size_of::<LeafPage>()
            + self.internal_pages.capacity() * size_of::<InternalPage>()
    }

    #[inline(always)]
    fn search(
        &self,
        tier: usize,
        query: &NodeBounds,
        best: &mut SearchResult,
        search_stack: &mut Vec<(usize, u8)>,
        peak_search_stack: &mut usize,
    ) {
        let Some(root) = self.root else {
            return;
        };
        if self.root_max_key <= best.key || !self.root_bounds.intersects(query) {
            return;
        }
        let mut page_index = match root.page_index() {
            PageIndex::Leaf(page_index) => {
                self.leaf_pages[page_index].scan(tier, page_index, query, best);
                return;
            }
            PageIndex::Internal(index) => index,
        };
        let mut mask = self.internal_pages[page_index].intersection_mask(query);
        'search: loop {
            let page = &self.internal_pages[page_index];
            while mask != 0 {
                let slot = highest_slot(mask);
                // A child's result may rule out all remaining siblings.
                if page.keys[slot] <= best.key {
                    break;
                }
                mask &= !(1 << slot);
                match page.children[slot].page_index() {
                    PageIndex::Leaf(index) => self.leaf_pages[index].scan(tier, index, query, best),
                    PageIndex::Internal(index) => {
                        // Save one mask per branch, not one entry per child.
                        // A single matching child needs no stack traffic.
                        if mask != 0 {
                            search_stack.push((page_index, mask));
                            *peak_search_stack = (*peak_search_stack).max(search_stack.len());
                        }
                        page_index = index;
                        mask = self.internal_pages[index].intersection_mask(query);
                        continue 'search;
                    }
                }
            }
            if best.key == self.root_max_key {
                search_stack.clear();
                return;
            }
            let Some(parent) = search_stack.pop() else {
                return;
            };
            (page_index, mask) = parent;
        }
    }

    #[inline(always)]
    fn insert(&mut self, bounds: NodeBounds, key: Key, insert_path: &mut Vec<PathStep>) {
        let Some(root) = self.root else {
            let mut page = LeafPage::new();
            page.push(Entry {
                bounds,
                key,
                child: (),
            });
            self.root = Some(NodeId::leaf_page(self.leaf_pages.len()));
            self.root_bounds = bounds;
            self.root_max_key = key;
            self.leaf_pages.push(page);
            return;
        };
        self.root_bounds = self.root_bounds.union(&bounds);
        self.root_max_key = cmp::max(self.root_max_key, key);

        insert_path.clear();
        let mut node = root;
        let leaf_index = loop {
            match node.page_index() {
                PageIndex::Leaf(page_index) => break page_index,
                PageIndex::Internal(page_index) => {
                    let page = &self.internal_pages[page_index];
                    let slot = page.choose_subtree(&bounds);
                    insert_path.push(PathStep { page_index, slot });
                    node = page.children[slot];
                }
            }
        };

        let mut split = None;
        let leaf_page = &mut self.leaf_pages[leaf_index];
        // The overwritten bounds is contained in the new one, whose key is at
        // least as great, so it can never decide a future query.
        if let Some(slot) = leaf_page.subsumed_slot(&bounds, key) {
            leaf_page.update_slot(slot, bounds, key);
        } else if !leaf_page.is_full() {
            leaf_page.push(Entry {
                bounds,
                key,
                child: (),
            });
        } else {
            let sibling = leaf_page.split(Entry {
                bounds,
                key,
                child: (),
            });
            let left = Entry {
                bounds: leaf_page.bounds(),
                key: leaf_page.max_key(),
                child: NodeId::leaf_page(leaf_index),
            };
            let right = Entry {
                bounds: sibling.bounds(),
                key: sibling.max_key(),
                child: NodeId::leaf_page(self.leaf_pages.len()),
            };
            self.leaf_pages.push(sibling);
            split = Some(Split { left, right });
        }

        for step in insert_path.iter().rev() {
            let page = &mut self.internal_pages[step.page_index];
            let Some(Split { left, right }) = split.take() else {
                // Neither this child's bounds nor its max key change, so no
                // ancestor's does either.
                if key <= page.keys[step.slot] && page.lanes.slot_contains(step.slot, &bounds) {
                    break;
                }
                // Pages below only redistributed their contents, so this page
                // gains exactly the new bounds.
                let merged_bounds = page.lanes.get(step.slot).union(&bounds);
                let merged_key = cmp::max(page.keys[step.slot], key);
                page.update_slot(step.slot, merged_bounds, merged_key);
                continue;
            };

            page.update_slot(step.slot, left.bounds, left.key);
            if !page.is_full() {
                page.push(right);
                continue;
            }
            let sibling = page.split(right);
            let left = Entry {
                bounds: page.bounds(),
                key: page.max_key(),
                child: NodeId::internal_page(step.page_index),
            };
            let right = Entry {
                bounds: sibling.bounds(),
                key: sibling.max_key(),
                child: NodeId::internal_page(self.internal_pages.len()),
            };
            self.internal_pages.push(sibling);
            split = Some(Split { left, right });
        }

        if let Some(Split { left, right }) = split {
            let mut new_root = InternalPage::new();
            new_root.push(left);
            new_root.push(right);
            self.root = Some(NodeId::internal_page(self.internal_pages.len()));
            self.internal_pages.push(new_root);
        }
    }
}

impl BoundsTree {
    /// Clears all bounds from the tree.
    pub(super) fn clear(&mut self) {
        if self.max_leaf.is_none() {
            self.clear_pending();
        }
        self.paint_order.clear();
        self.uses_tiers = false;
        for tier in &mut self.tiers {
            tier.clear();
        }
        self.scene_bounds = None;
        self.max_leaf = None;
        let insert_path_used = self.frame_peak_insert_path.max(self.insert_path.len());
        let search_stack_used = self.frame_peak_search_stack.max(self.search_stack.len());
        self.frame_peak_insert_path = 0;
        self.frame_peak_search_stack = 0;
        self.insert_path.clear();
        shrink_vec(
            &mut self.insert_path,
            &mut self.insert_path_retention,
            insert_path_used,
        );
        self.search_stack.clear();
        shrink_vec(
            &mut self.search_stack,
            &mut self.search_stack_retention,
            search_stack_used,
        );
    }

    #[cfg(test)]
    pub(super) fn allocated_bytes(&self) -> usize {
        self.tiers
            .iter()
            .map(PageTree::allocated_bytes)
            .sum::<usize>()
            + self.paint_order.allocated_bytes()
            + self.insert_path.capacity() * size_of::<PathStep>()
            + self.search_stack.capacity() * size_of::<(usize, u8)>()
    }

    fn clear_pending(&mut self) {
        self.next_repeat = None;
        // Reuse the buffer across similar frames, but release it when the
        // next run uses less than a quarter of its capacity.
        if self.pending.len() < self.pending.capacity() / 4 {
            self.pending = SmallVec::new();
        } else {
            self.pending.clear();
        }
    }

    /// Inserts bounds of the given kind into the tree and returns its assigned
    /// ordering.
    ///
    /// The ordering is one greater than the maximum ordering of any existing
    /// bounds that intersect with the new bounds. The new bounds share that
    /// maximum ordering instead if every intersecting bounds there has a kind
    /// of at most `max_shared_kind`, since those are drawn first.
    #[inline(always)]
    pub(super) fn insert(
        &mut self,
        new_bounds: Bounds<ScaledPixels>,
        kind: PrimitiveKind,
        max_shared_kind: PrimitiveKind,
    ) -> u32 {
        self.insert_with_min_order(new_bounds, kind, max_shared_kind, 1)
    }

    /// Ограничивает порядок снизу с учётом зависимостей между непересекающимися областями.
    #[inline(always)]
    pub(super) fn insert_with_min_order(
        &mut self,
        new_bounds: Bounds<ScaledPixels>,
        kind: PrimitiveKind,
        max_shared_kind: PrimitiveKind,
        min_order: u32,
    ) -> u32 {
        if new_bounds.is_empty() {
            return min_order.max(1);
        }
        if self.max_leaf.is_some() {
            self.insert_indexed(new_bounds, kind, max_shared_kind, min_order)
        } else {
            self.insert_initial(new_bounds, kind, max_shared_kind, min_order)
        }
    }

    fn insert_initial(
        &mut self,
        new_bounds: Bounds<ScaledPixels>,
        kind: PrimitiveKind,
        max_shared_kind: PrimitiveKind,
        min_order: u32,
    ) -> u32 {
        if min_order <= 1 && self.defer(new_bounds, kind, max_shared_kind) {
            return 1;
        }
        for index in 0..self.pending.len() {
            self.insert_indexed(self.pending[index], self.pending_kind, self.pending_kind, 1);
        }
        self.clear_pending();
        self.insert_indexed(new_bounds, kind, max_shared_kind, min_order)
    }

    fn defer(
        &mut self,
        new_bounds: Bounds<ScaledPixels>,
        kind: PrimitiveKind,
        max_shared_kind: PrimitiveKind,
    ) -> bool {
        // The first primitive gets order one. More of its kind get the
        // same order regardless of overlap if they can share that kind.
        if self.pending.is_empty() {
            self.pending_kind = kind;
            self.pending.push(new_bounds);
            return true;
        }
        if kind != self.pending_kind || kind > max_shared_kind {
            return false;
        }
        if let Some(next) = self.next_repeat {
            if self.pending[next] != new_bounds {
                return false;
            }
            self.next_repeat = Some((next + 1) % self.pending.len());
            return true;
        }

        let last = self.pending.len() - 1;
        if new_bounds.is_contained_within(&self.pending[last]) {
            return true;
        }
        if self.pending[last].is_contained_within(&new_bounds) {
            self.pending[last] = new_bounds;
            return true;
        }
        if last > 0 && self.pending[0] == new_bounds {
            self.next_repeat = Some(1);
            return true;
        }

        // Fall back to the index for out-of-order repeats. Scan only at
        // growth points to keep the cost linear.
        if self.pending.len() == self.pending.capacity()
            && self
                .pending
                .iter()
                .any(|bounds| new_bounds.is_contained_within(bounds))
        {
            return false;
        }
        self.pending.push(new_bounds);
        true
    }

    fn insert_indexed(
        &mut self,
        new_bounds: Bounds<ScaledPixels>,
        kind: PrimitiveKind,
        max_shared_kind: PrimitiveKind,
        min_order: u32,
    ) -> u32 {
        let new_bounds = NodeBounds::from_bounds(&new_bounds);
        let max_intersecting = self.find_max_key(&new_bounds);
        let ordering = match &max_intersecting {
            None => 1,
            Some((max_key, _)) if *max_key <= Key::new(max_key.ordering(), max_shared_kind) => {
                max_key.ordering()
            }
            Some((max_key, _)) => max_key.ordering() + 1,
        }
        .max(min_order);
        let key = Key::new(ordering, kind);

        // Any query intersecting the new bounds would also intersect the winner,
        // whose key is at least as great, so storing the new bounds changes nothing.
        // This holds later too: the winner is only overwritten by bounds that
        // contain it with a key at least as great.
        if let Some((max_key, winner)) = max_intersecting
            && key <= max_key
            && self.winner_contains(winner, &new_bounds)
        {
            return ordering;
        }

        let is_new_max = match &self.max_leaf {
            None => true,
            Some((_, max_key)) => key >= *max_key,
        };
        if is_new_max {
            self.max_leaf = Some((new_bounds, key));
        }
        if self.uses_tiers {
            self.insert_into_tier(new_bounds, key);
        } else {
            self.paint_order.push(new_bounds, key);
            if self.paint_order.is_scattered() {
                self.move_to_tiers();
            }
        }

        ordering
    }

    #[cold]
    fn move_to_tiers(&mut self) {
        self.uses_tiers = true;
        if let Some((bounds, key)) = self.paint_order.backdrop {
            self.insert_into_tier(bounds, key);
        }
        for index in 0..self.paint_order.len {
            let page = &self.paint_order.levels[0].pages[index / PAGE_CAPACITY];
            let slot = index % PAGE_CAPACITY;
            self.insert_into_tier(page.lanes.get(slot), page.keys[slot]);
        }
    }

    fn insert_into_tier(&mut self, bounds: NodeBounds, key: Key) {
        let scene_bounds = match &self.scene_bounds {
            None => bounds,
            Some(scene_bounds) => scene_bounds.union(&bounds),
        };
        self.scene_bounds = Some(scene_bounds);
        let tier = Self::tier_for(&bounds, &scene_bounds);
        self.tiers[tier].insert(bounds, key, &mut self.insert_path);
        self.frame_peak_insert_path = self.frame_peak_insert_path.max(self.insert_path.len());
    }

    fn tier_for(bounds: &NodeBounds, scene_bounds: &NodeBounds) -> usize {
        let half_perimeter = bounds.heuristic_half_perimeter();
        let scene_half_perimeter = scene_bounds.heuristic_half_perimeter();
        if half_perimeter > scene_half_perimeter * LARGE_TIER_MIN_FRACTION {
            0
        } else if half_perimeter > scene_half_perimeter * MEDIUM_TIER_MIN_FRACTION {
            1
        } else {
            2
        }
    }

    fn winner_contains(&self, winner: WinnerLocation, inner: &NodeBounds) -> bool {
        match winner {
            WinnerLocation::MaxLeaf => self
                .max_leaf
                .as_ref()
                .is_some_and(|(bounds, _)| bounds.contains(inner)),
            WinnerLocation::Backdrop => self
                .paint_order
                .backdrop
                .as_ref()
                .is_some_and(|(bounds, _)| bounds.contains(inner)),
            WinnerLocation::PaintOrder { page_index, slot } => self.paint_order.levels[0].pages
                [page_index]
                .lanes
                .slot_contains(slot, inner),
            WinnerLocation::Leaf {
                tier,
                page_index,
                slot,
            } => self.tiers[tier].leaf_pages[page_index]
                .lanes
                .slot_contains(slot, inner),
        }
    }

    /// Finds the maximum key among all bounds that intersect with the query,
    /// along with where the bounds that has it is stored.
    fn find_max_key(&mut self, query: &NodeBounds) -> Option<(Key, WinnerLocation)> {
        let (global_max_bounds, global_max_key) = self.max_leaf.as_ref()?;
        if global_max_bounds.intersects(query) {
            return Some((*global_max_key, WinnerLocation::MaxLeaf));
        }
        let global_max_key = *global_max_key;
        if !self.uses_tiers {
            return self.paint_order.find_max_key(query, global_max_key);
        }

        let mut best = SearchResult {
            key: Key::MIN,
            location: None,
        };
        for (tier_index, tier) in self.tiers.iter().enumerate() {
            tier.search(
                tier_index,
                query,
                &mut best,
                &mut self.search_stack,
                &mut self.frame_peak_search_stack,
            );
            if best.key == global_max_key {
                break;
            }
        }
        Some((best.key, best.location?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Bounds, Point, ScaledPixels, Size};
    use rand::{Rng, SeedableRng};

    #[test]
    fn test_insert() {
        let mut tree = BoundsTree::default();
        let (quad, shadow) = (PrimitiveKind::Quad, PrimitiveKind::Shadow);
        let bounds1 = bounds(0.0, 0.0, 10.0, 10.0);
        let bounds2 = bounds(5.0, 5.0, 10.0, 10.0);
        let bounds3 = bounds(10.0, 10.0, 10.0, 10.0);

        // Insert the bounds into the tree and verify the order is correct
        assert_eq!(tree.insert(bounds1, quad, shadow), 1);
        assert_eq!(tree.insert(bounds2, quad, shadow), 2);
        assert_eq!(tree.insert(bounds3, quad, shadow), 3);

        // Insert non-overlapping bounds and verify they can reuse orders
        let bounds4 = bounds(20.0, 20.0, 10.0, 10.0);
        let bounds5 = bounds(40.0, 40.0, 10.0, 10.0);
        let bounds6 = bounds(25.0, 25.0, 10.0, 10.0);
        assert_eq!(tree.insert(bounds4, quad, shadow), 1); // bounds4 does not overlap with bounds1, bounds2, or bounds3
        assert_eq!(tree.insert(bounds5, quad, shadow), 1); // bounds5 does not overlap with any other bounds
        assert_eq!(tree.insert(bounds6, quad, shadow), 2); // bounds6 overlaps with bounds4, so it should have a different order
    }

    #[test]
    fn test_random_iterations() {
        let max_bounds = 100;
        for seed in 1..=1000 {
            let mut tree = BoundsTree::default();
            let mut rng = rand::rngs::StdRng::seed_from_u64(seed as u64);
            let mut expected_quads: Vec<(Bounds<ScaledPixels>, u32, PrimitiveKind)> = Vec::new();
            let kinds = [
                PrimitiveKind::Shadow,
                PrimitiveKind::Quad,
                PrimitiveKind::Path,
                PrimitiveKind::Underline,
            ];

            // Insert a random number of random AABBs into the tree.
            let num_bounds = rng.random_range(1..=max_bounds);
            for _ in 0..num_bounds {
                let min_x: f32 = rng.random_range(-100.0..100.0);
                let min_y: f32 = rng.random_range(-100.0..100.0);
                let width: f32 = rng.random_range(0.0..50.0);
                let height: f32 = rng.random_range(0.0..50.0);
                let bounds = bounds(min_x, min_y, width, height);
                let kind = kinds[rng.random_range(0..kinds.len())];
                let max_shared_kind = kinds[rng.random_range(0..kinds.len())];

                let max_intersecting = expected_quads
                    .iter()
                    .filter(|quad| quad.0.intersects(&bounds))
                    .map(|quad| (quad.1, quad.2))
                    .max();
                let expected_ordering = match max_intersecting {
                    None => 1,
                    Some((ordering, max_kind)) if max_kind <= max_shared_kind => ordering,
                    Some((ordering, _)) => ordering + 1,
                };
                expected_quads.push((bounds, expected_ordering, kind));

                let actual_ordering = tree.insert(bounds, kind, max_shared_kind);
                assert_eq!(actual_ordering, expected_ordering);
            }
        }
    }

    const ITEM_COUNT: usize = 2_500;
    const INVARIANT_CHECK_INTERVAL: usize = 97;

    const ALL_KINDS: [PrimitiveKind; 9] = [
        PrimitiveKind::Shadow,
        PrimitiveKind::Quad,
        PrimitiveKind::Path,
        PrimitiveKind::Underline,
        PrimitiveKind::MonochromeSprite,
        PrimitiveKind::SubpixelSprite,
        PrimitiveKind::PolychromeSprite,
        PrimitiveKind::Surface,
        PrimitiveKind::NativeView,
    ];

    #[derive(Clone, Copy, Debug)]
    enum KindMode {
        Shared,
        MonochromeSpriteUnderline,
        QuadShadow,
        AllKinds,
    }

    const KIND_MODES: [KindMode; 4] = [
        KindMode::Shared,
        KindMode::MonochromeSpriteUnderline,
        KindMode::QuadShadow,
        KindMode::AllKinds,
    ];

    impl KindMode {
        fn kinds(self, rng: &mut impl Rng) -> (PrimitiveKind, PrimitiveKind) {
            match self {
                KindMode::Shared => (PrimitiveKind::Quad, PrimitiveKind::Quad),
                KindMode::MonochromeSpriteUnderline => {
                    (PrimitiveKind::MonochromeSprite, PrimitiveKind::Underline)
                }
                KindMode::QuadShadow => (PrimitiveKind::Quad, PrimitiveKind::Shadow),
                KindMode::AllKinds => (
                    ALL_KINDS[rng.random_range(0..ALL_KINDS.len())],
                    ALL_KINDS[rng.random_range(0..ALL_KINDS.len())],
                ),
            }
        }
    }

    fn bounds(x: f32, y: f32, width: f32, height: f32) -> Bounds<ScaledPixels> {
        Bounds {
            origin: Point {
                x: ScaledPixels(x),
                y: ScaledPixels(y),
            },
            size: Size {
                width: ScaledPixels(width),
                height: ScaledPixels(height),
            },
        }
    }

    fn expected_ordering(
        inserted: &[(Bounds<ScaledPixels>, u32, PrimitiveKind)],
        new_bounds: &Bounds<ScaledPixels>,
        max_shared_kind: PrimitiveKind,
    ) -> u32 {
        let max_intersecting = inserted
            .iter()
            .filter(|(bounds, _, _)| bounds.intersects(new_bounds))
            .map(|(_, ordering, kind)| (*ordering, *kind))
            .max();
        match max_intersecting {
            None => 1,
            Some((ordering, max_kind)) if max_kind <= max_shared_kind => ordering,
            Some((ordering, _)) => ordering + 1,
        }
    }

    /// Inserts every item into `tree` and a brute-force oracle, asserting that
    /// they agree on every ordering and that the tree stays well-formed.
    fn assert_matches_oracle(
        tree: &mut BoundsTree,
        items: &[(Bounds<ScaledPixels>, PrimitiveKind, PrimitiveKind)],
        label: &str,
    ) {
        let mut inserted: Vec<(Bounds<ScaledPixels>, u32, PrimitiveKind)> =
            Vec::with_capacity(items.len());
        for (item_index, (new_bounds, kind, max_shared_kind)) in items.iter().enumerate() {
            let expected = expected_ordering(&inserted, new_bounds, *max_shared_kind);
            let actual = tree.insert(*new_bounds, *kind, *max_shared_kind);
            assert_eq!(
                actual, expected,
                "{label}: item {item_index} {new_bounds:?} kind {kind:?} max shared {max_shared_kind:?}"
            );
            inserted.push((*new_bounds, expected, *kind));
            if item_index % INVARIANT_CHECK_INTERVAL == 0 {
                assert_invariants(tree, inserted.len(), label);
            }
        }
        assert_invariants(tree, inserted.len(), label);
    }

    fn covers(outer: &NodeBounds, inner: &NodeBounds) -> bool {
        outer.min_x <= inner.min_x
            && inner.max_x <= outer.max_x
            && outer.min_y <= inner.min_y
            && inner.max_y <= outer.max_y
    }

    fn assert_invariants(tree: &BoundsTree, inserted_count: usize, label: &str) {
        assert!(
            tree.pending.is_empty() || tree.max_leaf.is_none(),
            "{label}"
        );
        let (paint_order_count, mut max_key) = assert_paint_order_invariants(tree, label);
        let mut stored_count = tree.pending.len() + paint_order_count;
        for (tier_index, tier) in tree.tiers.iter().enumerate() {
            let label = format!("{label} tier {tier_index}");
            stored_count += assert_tier_invariants(tier, &label);
            if tier.root.is_some() {
                max_key = cmp::max(max_key, Some(tier.root_max_key));
                let Some(scene_bounds) = &tree.scene_bounds else {
                    panic!("{label}: missing scene bounds");
                };
                assert!(covers(scene_bounds, &tier.root_bounds), "{label}");
            }
        }
        assert!(stored_count <= inserted_count, "{label}");
        assert_eq!(
            tree.max_leaf
                .as_ref()
                .map(|(_, max_leaf_key)| *max_leaf_key),
            max_key,
            "{label}"
        );
        if !tree.uses_tiers {
            assert!(tree.scene_bounds.is_none(), "{label}");
        }
    }

    /// Returns the number of bounds outside of the tiers and their greatest key.
    fn assert_paint_order_invariants(tree: &BoundsTree, label: &str) -> (usize, Option<Key>) {
        if tree.uses_tiers {
            return (0, None);
        }
        let index = &tree.paint_order;
        let mut max_key = index.backdrop.as_ref().map(|(_, key)| *key);
        let mut expected_pages = index.len.div_ceil(PAGE_CAPACITY);
        for (depth, level) in index.levels.iter().enumerate() {
            assert_eq!(level.pages.len(), expected_pages, "{label} level {depth}");
            for (page_index, page) in level.pages.iter().enumerate() {
                max_key = cmp::max(max_key, page.keys.iter().copied().max());
                let Some(parent) = index
                    .levels
                    .get(depth + 1)
                    .and_then(|parents| parents.pages.get(page_index / PAGE_CAPACITY))
                else {
                    assert!(level.pages.len() <= 1, "{label} level {depth}");
                    continue;
                };
                let slot = page_index % PAGE_CAPACITY;
                assert_eq!(Some(parent.keys[slot]), page.keys.iter().copied().max());
                let used = if depth == 0 {
                    (index.len - page_index * PAGE_CAPACITY).min(PAGE_CAPACITY)
                } else {
                    (index.levels[depth - 1].pages.len() - page_index * PAGE_CAPACITY)
                        .min(PAGE_CAPACITY)
                };
                for child in 0..used {
                    assert!(
                        covers(&parent.lanes.get(slot), &page.lanes.get(child)),
                        "{label} level {depth}"
                    );
                }
            }
            expected_pages = if expected_pages > 1 {
                expected_pages.div_ceil(PAGE_CAPACITY)
            } else {
                0
            };
        }
        (index.len + usize::from(index.backdrop.is_some()), max_key)
    }

    /// A tree that doesn't wait for scattered bounds before it uses the tiers.
    fn tree_with_tiers() -> BoundsTree {
        BoundsTree {
            uses_tiers: true,
            ..BoundsTree::default()
        }
    }

    /// Returns the number of stored bounds.
    fn assert_tier_invariants(tier: &PageTree, label: &str) -> usize {
        let Some(root) = tier.root else {
            assert!(tier.leaf_pages.is_empty(), "{label}");
            assert!(tier.internal_pages.is_empty(), "{label}");
            return 0;
        };

        let mut visited_leaf_pages = vec![false; tier.leaf_pages.len()];
        let mut visited_internal_pages = vec![false; tier.internal_pages.len()];
        let mut leaf_depth = None;
        let mut stored_count = 0;
        let mut stack = vec![(root, 0usize)];
        while let Some((node, depth)) = stack.pop() {
            match node.page_index() {
                PageIndex::Leaf(page_index) => {
                    assert!(!visited_leaf_pages[page_index], "{label}: leaf page reused");
                    visited_leaf_pages[page_index] = true;
                    assert_eq!(
                        *leaf_depth.get_or_insert(depth),
                        depth,
                        "{label}: leaf pages at different depths"
                    );
                    let page = &tier.leaf_pages[page_index];
                    assert!((1..=PAGE_CAPACITY).contains(&page.len()), "{label}");
                    assert!(page.keys[..page.len()].is_sorted(), "{label}");
                    assert!(page.keys[0] > Key::MIN, "{label}");
                    stored_count += page.len();
                }
                PageIndex::Internal(page_index) => {
                    assert!(
                        !visited_internal_pages[page_index],
                        "{label}: internal page reused"
                    );
                    visited_internal_pages[page_index] = true;
                    let page = &tier.internal_pages[page_index];
                    let min_len = if node == root { 2 } else { 1 };
                    assert!((min_len..=PAGE_CAPACITY).contains(&page.len()), "{label}");
                    assert!(page.keys[..page.len()].is_sorted(), "{label}");
                    let children_are_leaves = page.children[0].is_leaf_page();
                    for slot in 0..page.len() {
                        let child = page.children[slot];
                        assert_eq!(child.is_leaf_page(), children_are_leaves, "{label}");
                        let (child_bounds, child_max_key) = page_summary(tier, child);
                        assert_eq!(page.keys[slot], child_max_key, "{label}: stale max key");
                        let slot_bounds = page.lanes.get(slot);
                        assert!(
                            covers(&slot_bounds, &child_bounds),
                            "{label}: {slot_bounds:?} does not cover child {child_bounds:?}"
                        );
                        stack.push((child, depth + 1));
                    }
                }
            }
        }

        assert!(visited_leaf_pages.iter().all(|visited| *visited), "{label}");
        assert!(
            visited_internal_pages.iter().all(|visited| *visited),
            "{label}"
        );
        let (root_page_bounds, root_page_max_key) = page_summary(tier, root);
        assert_eq!(tier.root_max_key, root_page_max_key, "{label}");
        assert!(covers(&tier.root_bounds, &root_page_bounds), "{label}");
        stored_count
    }

    fn page_summary(tier: &PageTree, node: NodeId) -> (NodeBounds, Key) {
        match node.page_index() {
            PageIndex::Leaf(page_index) => {
                let page = &tier.leaf_pages[page_index];
                (page.bounds(), page.max_key())
            }
            PageIndex::Internal(page_index) => {
                let page = &tier.internal_pages[page_index];
                (page.bounds(), page.max_key())
            }
        }
    }

    fn stored_count(tree: &BoundsTree) -> usize {
        tree.tiers
            .iter()
            .flat_map(|tier| &tier.leaf_pages)
            .map(|page| page.len())
            .sum::<usize>()
            + tree.pending.len()
            + tree.paint_order.len
            + usize::from(tree.paint_order.backdrop.is_some())
    }

    fn tree_height(tree: &BoundsTree) -> usize {
        tree.tiers
            .iter()
            .map(|tier| {
                let mut height = 0;
                let mut node = tier.root;
                while let Some(current) = node {
                    height += 1;
                    node = match current.page_index() {
                        PageIndex::Leaf(_) => None,
                        PageIndex::Internal(page_index) => {
                            Some(tier.internal_pages[page_index].children[0])
                        }
                    };
                }
                height
            })
            .max()
            .unwrap_or(0)
    }

    fn log_uniform(rng: &mut impl Rng, min: f32, max: f32) -> f32 {
        rng.random_range(min.ln()..max.ln()).exp()
    }

    fn overlap_scenario(rng: &mut impl Rng) -> Vec<Bounds<ScaledPixels>> {
        (0..ITEM_COUNT)
            .map(|_| {
                bounds(
                    rng.random_range(0.0..200.0),
                    rng.random_range(0.0..200.0),
                    rng.random_range(10.0..100.0),
                    rng.random_range(10.0..100.0),
                )
            })
            .collect()
    }

    fn nested_shrinking_scenario() -> Vec<Bounds<ScaledPixels>> {
        (0..ITEM_COUNT)
            .map(|item_index| {
                let inset = item_index as f32 * 0.2;
                bounds(inset, inset, 1_200.0 - inset * 2.0, 1_000.0 - inset * 2.0)
            })
            .collect()
    }

    fn nested_growing_scenario() -> Vec<Bounds<ScaledPixels>> {
        let mut items = nested_shrinking_scenario();
        items.reverse();
        items
    }

    fn clusters_scenario(rng: &mut impl Rng) -> Vec<Bounds<ScaledPixels>> {
        let centers: Vec<(f32, f32)> = (0..24)
            .map(|_| {
                (
                    rng.random_range(0.0..4_000.0),
                    rng.random_range(0.0..3_000.0),
                )
            })
            .collect();
        (0..ITEM_COUNT)
            .map(|_| {
                let (center_x, center_y) = centers[rng.random_range(0..centers.len())];
                bounds(
                    center_x + rng.random_range(-60.0..60.0),
                    center_y + rng.random_range(-60.0..60.0),
                    rng.random_range(1.0..40.0),
                    rng.random_range(1.0..40.0),
                )
            })
            .collect()
    }

    fn grid_scenario(rng: &mut impl Rng) -> Vec<Bounds<ScaledPixels>> {
        let columns = 50;
        (0..ITEM_COUNT)
            .map(|item_index| {
                let column = (item_index % columns) as f32;
                let row = (item_index / columns) as f32;
                if rng.random_ratio(1, 10) {
                    bounds(
                        column * 20.0 - 5.0,
                        row * 20.0 - 5.0,
                        rng.random_range(20.0..90.0),
                        rng.random_range(20.0..90.0),
                    )
                } else {
                    bounds(column * 20.0, row * 20.0, 20.0, 20.0)
                }
            })
            .collect()
    }

    fn stripes_scenario(rng: &mut impl Rng) -> Vec<Bounds<ScaledPixels>> {
        (0..ITEM_COUNT)
            .map(|item_index| {
                let offset = (item_index % 200) as f32 * 18.0;
                if item_index % 2 == 0 {
                    bounds(0.0, offset, 3_600.0, rng.random_range(4.0..24.0))
                } else {
                    bounds(offset, 0.0, rng.random_range(4.0..24.0), 3_600.0)
                }
            })
            .collect()
    }

    fn overlay_scenario(rng: &mut impl Rng) -> Vec<Bounds<ScaledPixels>> {
        (0..ITEM_COUNT)
            .map(|item_index| {
                if item_index % 250 == 249 {
                    bounds(
                        rng.random_range(-50.0..50.0),
                        rng.random_range(-50.0..50.0),
                        rng.random_range(800.0..1_200.0),
                        rng.random_range(600.0..900.0),
                    )
                } else {
                    bounds(
                        rng.random_range(0.0..1_000.0),
                        rng.random_range(0.0..800.0),
                        rng.random_range(2.0..60.0),
                        rng.random_range(2.0..20.0),
                    )
                }
            })
            .collect()
    }

    fn random_scenario(rng: &mut impl Rng) -> Vec<Bounds<ScaledPixels>> {
        (0..ITEM_COUNT)
            .map(|_| {
                bounds(
                    rng.random_range(-500.0..3_000.0),
                    rng.random_range(-500.0..2_000.0),
                    log_uniform(rng, 0.5, 2_000.0),
                    log_uniform(rng, 0.5, 2_000.0),
                )
            })
            .collect()
    }

    /// Panes with a background, rows of short bounds and a few that span several
    /// rows, then a menu above them, each painted from top to bottom.
    fn panes_scenario(rng: &mut impl Rng) -> Vec<Bounds<ScaledPixels>> {
        let mut items = vec![bounds(0.0, 0.0, 3_000.0, 2_000.0)];
        for (left, top, width, height) in [
            (0.0, 0.0, 500.0, 2_000.0),
            (500.0, 0.0, 1_500.0, 2_000.0),
            (2_000.0, 0.0, 1_000.0, 2_000.0),
            (700.0, 300.0, 600.0, 700.0),
        ] {
            items.push(bounds(left, top, width, height));
            for row in 0..(height / 20.0) as usize {
                let row_top = top + row as f32 * 20.0;
                if rng.random_ratio(1, 8) {
                    items.push(bounds(left, row_top, width, 20.0));
                }
                let mut x = left + 4.0;
                while x < left + width - 100.0 {
                    let word = rng.random_range(10.0..90.0);
                    items.push(bounds(x, row_top + 2.0, word, 16.0));
                    x += word + rng.random_range(-2.0..60.0);
                }
                if rng.random_ratio(1, 16) {
                    items.push(bounds(left + 30.0, row_top - 30.0, 80.0, 70.0));
                }
            }
        }
        items
    }

    fn with_kinds(
        items: &[Bounds<ScaledPixels>],
        mode: KindMode,
        rng: &mut impl Rng,
    ) -> Vec<(Bounds<ScaledPixels>, PrimitiveKind, PrimitiveKind)> {
        items
            .iter()
            .map(|item| {
                let (kind, max_shared_kind) = mode.kinds(rng);
                (*item, kind, max_shared_kind)
            })
            .collect()
    }

    fn assert_scenario_matches_oracle(name: &str, items: &[Bounds<ScaledPixels>], seed: u64) {
        for mode in KIND_MODES {
            let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
            let label = format!("{name} {mode:?} seed {seed}");
            let items = with_kinds(items, mode, &mut rng);
            assert_matches_oracle(&mut BoundsTree::default(), &items, &label);
            assert_matches_oracle(&mut tree_with_tiers(), &items, &label);
        }
    }

    #[test]
    fn test_oracle_overlap() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(1);
        assert_scenario_matches_oracle("overlap", &overlap_scenario(&mut rng), 1);
    }

    #[test]
    fn test_oracle_nested_shrinking() {
        assert_scenario_matches_oracle("nested shrinking", &nested_shrinking_scenario(), 2);
    }

    #[test]
    fn test_oracle_nested_growing() {
        assert_scenario_matches_oracle("nested growing", &nested_growing_scenario(), 3);
    }

    #[test]
    fn test_oracle_clusters() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(4);
        assert_scenario_matches_oracle("clusters", &clusters_scenario(&mut rng), 4);
    }

    #[test]
    fn test_oracle_grid() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(5);
        assert_scenario_matches_oracle("grid", &grid_scenario(&mut rng), 5);
    }

    #[test]
    fn test_oracle_stripes() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(6);
        assert_scenario_matches_oracle("stripes", &stripes_scenario(&mut rng), 6);
    }

    #[test]
    fn test_oracle_overlay() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);
        assert_scenario_matches_oracle("overlay", &overlay_scenario(&mut rng), 7);
    }

    #[test]
    fn test_oracle_panes() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(14);
        let items = panes_scenario(&mut rng);
        assert_scenario_matches_oracle("panes", &items, 14);
        assert!(!uses_tiers_for(&items));
        assert!(uses_tiers_for(&random_scenario(&mut rng)));
    }

    fn uses_tiers_for(items: &[Bounds<ScaledPixels>]) -> bool {
        let mut tree = BoundsTree::default();
        for item in items {
            tree.insert(*item, PrimitiveKind::Quad, PrimitiveKind::Shadow);
        }
        tree.uses_tiers
    }

    #[test]
    fn test_oracle_random() {
        for seed in [8, 9, 10] {
            let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
            assert_scenario_matches_oracle("random", &random_scenario(&mut rng), seed);
        }
    }

    #[test]
    fn test_union_keeps_exact_corners() {
        let mut tree = BoundsTree::default();
        let (quad, path, shadow) = (
            PrimitiveKind::Quad,
            PrimitiveKind::Path,
            PrimitiveKind::Shadow,
        );
        assert_eq!(tree.insert(bounds(0.0, 0.0, 0.1, 10.0), quad, shadow), 1);
        // Stored as an origin and size, the union of these would put its right
        // edge at `-1000.0 + 1000.1`, which rounds to just below `0.1`.
        assert_eq!(
            tree.insert(bounds(-1000.0, 0.0, 1.0, 10.0), path, shadow),
            1
        );
        assert_eq!(
            tree.insert(bounds(0.09999, 0.0, 1.0, 10.0), quad, shadow),
            2
        );
    }

    #[test]
    fn test_nested_bounds_are_subsumed() {
        let (quad, shadow) = (PrimitiveKind::Quad, PrimitiveKind::Shadow);

        let mut shrinking = BoundsTree::default();
        for item in nested_shrinking_scenario() {
            assert_eq!(shrinking.insert(item, quad, quad), 1);
        }
        assert_eq!(stored_count(&shrinking), 1);
        assert_invariants(&shrinking, ITEM_COUNT, "shrinking");

        let mut growing = BoundsTree::default();
        for item in nested_growing_scenario() {
            assert_eq!(growing.insert(item, quad, quad), 1);
        }
        assert_eq!(stored_count(&growing), 1);
        assert_invariants(&growing, ITEM_COUNT, "growing");

        // Each bounds needs a new ordering, so it can never be dropped in favor
        // of the bounds containing it, but it does replace the one it contains.
        let mut incrementing = BoundsTree::default();
        for (item_index, item) in nested_growing_scenario().into_iter().enumerate() {
            assert_eq!(
                incrementing.insert(item, quad, shadow),
                item_index as u32 + 1
            );
        }
        assert_eq!(stored_count(&incrementing), 1);

        let mut disjoint = tree_with_tiers();
        for item_index in 0..ITEM_COUNT {
            let item = bounds(item_index as f32 * 10.0, 0.0, 5.0, 5.0);
            assert_eq!(disjoint.insert(item, quad, shadow), 1);
        }
        assert_eq!(stored_count(&disjoint), ITEM_COUNT);
        assert_invariants(&disjoint, ITEM_COUNT, "disjoint");
        assert!(
            tree_height(&disjoint) <= 6,
            "height {}",
            tree_height(&disjoint)
        );
    }

    #[test]
    fn signed_zero_edges_touch_without_overlapping() {
        let mut tree = BoundsTree::default();
        let (quad, shadow) = (PrimitiveKind::Quad, PrimitiveKind::Shadow);
        assert_eq!(tree.insert(bounds(-1.0, 0.0, 1.0, 1.0), quad, shadow), 1);
        assert_eq!(tree.insert(bounds(-0.0, 0.0, 1.0, 1.0), quad, shadow), 1);
    }

    #[test]
    fn test_touching_edges() {
        let mut tree = BoundsTree::default();
        let (quad, shadow) = (PrimitiveKind::Quad, PrimitiveKind::Shadow);
        assert_eq!(tree.insert(bounds(0.0, 0.0, 10.0, 10.0), quad, shadow), 1);
        assert_eq!(tree.insert(bounds(10.0, 0.0, 10.0, 10.0), quad, shadow), 1);
        assert_eq!(tree.insert(bounds(0.0, 10.0, 10.0, 10.0), quad, shadow), 1);
        assert_eq!(tree.insert(bounds(10.0, 10.0, 10.0, 10.0), quad, shadow), 1);
        assert_eq!(
            tree.insert(bounds(-10.0, -10.0, 10.0, 10.0), quad, shadow),
            1
        );
        assert_eq!(tree.insert(bounds(9.0, 9.0, 2.0, 2.0), quad, shadow), 2);

        let mut rng = rand::rngs::StdRng::seed_from_u64(11);
        let items: Vec<_> = (0..ITEM_COUNT)
            .map(|_| {
                let (kind, max_shared_kind) = KindMode::AllKinds.kinds(&mut rng);
                let item = bounds(
                    rng.random_range(0..40) as f32 * 5.0,
                    rng.random_range(0..40) as f32 * 5.0,
                    rng.random_range(0..6) as f32 * 5.0,
                    rng.random_range(0..6) as f32 * 5.0,
                );
                (item, kind, max_shared_kind)
            })
            .collect();
        assert_matches_oracle(&mut BoundsTree::default(), &items, "touching");
        assert_matches_oracle(&mut tree_with_tiers(), &items, "touching");
    }

    #[test]
    fn test_zero_and_negative_sizes() {
        let mut tree = BoundsTree::default();
        let (quad, shadow) = (PrimitiveKind::Quad, PrimitiveKind::Shadow);
        assert_eq!(tree.insert(bounds(0.0, 0.0, 100.0, 100.0), quad, shadow), 1);
        assert_eq!(tree.insert(bounds(10.0, 10.0, 0.0, 0.0), quad, shadow), 1);
        assert_eq!(tree.insert(bounds(10.0, 10.0, 0.0, 10.0), quad, shadow), 1);
        assert_eq!(
            tree.insert(bounds(50.0, 50.0, -10.0, -10.0), quad, shadow),
            1
        );
        assert_eq!(tree.insert(bounds(50.0, 50.0, 10.0, 10.0), quad, shadow), 2);
        assert_eq!(tree.insert(bounds(200.0, 200.0, 0.0, 0.0), quad, shadow), 1);
        assert_eq!(tree.insert(bounds(200.0, 200.0, 0.0, 0.0), quad, shadow), 1);
        assert_eq!(
            tree.insert(bounds(300.0, 300.0, -10.0, -10.0), quad, shadow),
            1
        );
        assert_eq!(
            tree.insert(bounds(300.0, 300.0, -10.0, -10.0), quad, shadow),
            1
        );

        let mut rng = rand::rngs::StdRng::seed_from_u64(12);
        for mode in KIND_MODES {
            let items: Vec<_> = (0..ITEM_COUNT)
                .map(|_| {
                    let (kind, max_shared_kind) = mode.kinds(&mut rng);
                    let item = bounds(
                        rng.random_range(-300.0..300.0),
                        rng.random_range(-300.0..300.0),
                        rng.random_range(-80.0..80.0),
                        rng.random_range(-80.0..80.0),
                    );
                    (item, kind, max_shared_kind)
                })
                .collect();
            let label = format!("negative sizes {mode:?}");
            assert_matches_oracle(&mut BoundsTree::default(), &items, &label);
            assert_matches_oracle(&mut tree_with_tiers(), &items, &label);
        }
    }

    #[test]
    fn test_negative_coordinates() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(13);
        let items: Vec<_> = (0..ITEM_COUNT)
            .map(|_| {
                let (kind, max_shared_kind) = KindMode::AllKinds.kinds(&mut rng);
                let item = bounds(
                    rng.random_range(-5_000.0..-1_000.0),
                    rng.random_range(-5_000.0..-1_000.0),
                    log_uniform(&mut rng, 1.0, 1_500.0),
                    log_uniform(&mut rng, 1.0, 1_500.0),
                );
                (item, kind, max_shared_kind)
            })
            .collect();
        assert_matches_oracle(&mut BoundsTree::default(), &items, "negative coordinates");
        assert_matches_oracle(&mut tree_with_tiers(), &items, "negative coordinates");
    }

    #[test]
    fn shared_order_preserves_disjoint_bounds_until_indexing() {
        let (quad, shadow) = (PrimitiveKind::Quad, PrimitiveKind::Shadow);
        let mut tree = BoundsTree::default();
        let item = |index: usize| bounds(index as f32 * 10.0, 0.0, 5.0, 5.0);
        for index in 0..100 {
            assert_eq!(tree.insert(item(index), quad, quad), 1);
        }
        assert!(tree.tiers.iter().all(|tier| tier.root.is_none()));

        assert_eq!(tree.insert(item(0), quad, shadow), 2);
        assert_eq!(tree.insert(item(50), shadow, shadow), 2);
        assert_eq!(tree.insert(item(99), shadow, shadow), 2);
        assert_eq!(tree.insert(bounds(5.0, 0.0, 5.0, 5.0), shadow, shadow), 1);

        tree.clear();
        tree.insert(item(0), quad, quad);
        tree.insert(item(1), quad, quad);
        tree.clear();
        assert!(!tree.pending.spilled());
        assert_eq!(tree.insert(item(0), shadow, shadow), 1);
        assert_eq!(tree.insert(item(1), shadow, shadow), 1);
    }

    #[test]
    fn repeated_bounds_only_need_indexing_when_the_sequence_changes() {
        let (quad, shadow) = (PrimitiveKind::Quad, PrimitiveKind::Shadow);
        let mut tree = BoundsTree::default();
        let item = |index: usize| bounds(index as f32 * 10.0, 0.0, 5.0, 5.0);
        for count in [2, 7, 128] {
            tree.clear();
            for index in 0..ITEM_COUNT {
                assert_eq!(tree.insert(item(index % count), quad, quad), 1);
            }
            assert_eq!(tree.pending.len(), count);
            assert!(tree.max_leaf.is_none());

            assert_eq!(tree.insert(item(count), quad, quad), 1);
            assert!(tree.max_leaf.is_some());
            assert_eq!(tree.insert(item(count), shadow, shadow), 2);
            assert_eq!(tree.insert(item(count - 1), shadow, shadow), 2);
        }

        for _ in 0..2 {
            tree.clear();
            for index in [0, 1, 0] {
                assert_eq!(tree.insert(item(index), quad, quad), 1);
            }
            assert!(tree.max_leaf.is_none());
        }
        assert_eq!(tree.insert(item(1), quad, shadow), 2);
    }

    #[test]
    fn test_clear_reuse() {
        let mut tree = BoundsTree::default();
        for seed in 15..18 {
            let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
            let items = with_kinds(&random_scenario(&mut rng), KindMode::AllKinds, &mut rng);
            tree.clear();
            assert_invariants(&tree, 0, "cleared");
            assert_matches_oracle(&mut tree, &items, &format!("clear reuse seed {seed}"));
        }
    }

    #[test]
    fn test_scaled_pixels_edge_values() {
        let edge_values = [
            -0.0,
            0.0,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::MAX,
            f32::MIN,
            f32::NAN,
            -f32::NAN,
            f32::from_bits(0x7fc0_0001),
            f32::from_bits(0xffc0_0001),
        ];
        let mut rng = rand::rngs::StdRng::seed_from_u64(20);
        let value = |rng: &mut rand::rngs::StdRng, min: f32, max: f32| {
            if rng.random_ratio(1, 6) {
                edge_values[rng.random_range(0..edge_values.len())]
            } else {
                rng.random_range(min..max)
            }
        };
        for mode in KIND_MODES {
            let items: Vec<_> = (0..ITEM_COUNT)
                .map(|_| {
                    let (kind, max_shared_kind) = mode.kinds(&mut rng);
                    let item = bounds(
                        value(&mut rng, -200.0, 200.0),
                        value(&mut rng, -200.0, 200.0),
                        value(&mut rng, -20.0, 100.0),
                        value(&mut rng, -20.0, 100.0),
                    );
                    (item, kind, max_shared_kind)
                })
                .collect();
            let label = format!("scaled pixels edge values {mode:?}");
            assert_matches_oracle(&mut BoundsTree::default(), &items, &label);
            assert_matches_oracle(&mut tree_with_tiers(), &items, &label);
        }
    }

    #[test]
    fn test_shrinks_pages_after_sustained_low_usage() {
        let mut tree = BoundsTree::default();
        let (quad, shadow) = (PrimitiveKind::Quad, PrimitiveKind::Shadow);

        // Populate enough disjoint bounds to grow page storage well past 16 KiB.
        for i in 0..2_000 {
            let x = (i % 50) as f32 * 20.0;
            let y = (i / 50) as f32 * 20.0;
            tree.insert(bounds(x, y, 10.0, 10.0), quad, shadow);
        }
        let peak_bytes = tree.allocated_bytes();
        assert!(peak_bytes > crate::scene::MAX_IDLE_SCENE_BUFFER_BYTES * 2);

        // First clear records the spike frame and must keep capacity intact.
        tree.clear();
        assert_eq!(tree.allocated_bytes(), peak_bytes);

        // Sustained low usage must wait for the full hysteresis window.
        for _ in 0..(crate::scene::SCENE_BUFFER_SHRINK_FRAMES - 1) {
            for i in 0..4 {
                tree.insert(bounds(i as f32 * 20.0, 0.0, 10.0, 10.0), quad, shadow);
            }
            tree.clear();
        }
        assert_eq!(tree.allocated_bytes(), peak_bytes);

        // One more low-usage frame crosses the threshold and shrinks page storage.
        for i in 0..4 {
            tree.insert(bounds(i as f32 * 20.0, 0.0, 10.0, 10.0), quad, shadow);
        }
        tree.clear();
        assert!(
            tree.allocated_bytes() < peak_bytes / 4,
            "expected bounds tree capacity to shrink from {peak_bytes}, got {}",
            tree.allocated_bytes()
        );

        // Tree remains correct after shrinking.
        let mut rng = rand::rngs::StdRng::seed_from_u64(42);
        let items = with_kinds(&random_scenario(&mut rng), KindMode::AllKinds, &mut rng);
        assert_matches_oracle(&mut tree, &items, "after shrink");
    }

    #[test]
    fn test_hysteresis_resets_when_usage_recovers() {
        let mut tree = BoundsTree::default();
        let (quad, shadow) = (PrimitiveKind::Quad, PrimitiveKind::Shadow);

        for i in 0..2_000 {
            let x = (i % 50) as f32 * 20.0;
            let y = (i / 50) as f32 * 20.0;
            tree.insert(bounds(x, y, 10.0, 10.0), quad, shadow);
        }
        let peak_bytes = tree.allocated_bytes();
        tree.clear();

        // Almost exhaust the shrink window.
        for _ in 0..(crate::scene::SCENE_BUFFER_SHRINK_FRAMES - 1) {
            tree.insert(bounds(0.0, 0.0, 10.0, 10.0), quad, shadow);
            tree.clear();
        }
        assert_eq!(tree.allocated_bytes(), peak_bytes);

        // A recovery frame resets the counter so another full window is required.
        for i in 0..1_200 {
            let x = (i % 50) as f32 * 20.0;
            let y = (i / 50) as f32 * 20.0;
            tree.insert(bounds(x, y, 10.0, 10.0), quad, shadow);
        }
        tree.clear();
        assert_eq!(tree.allocated_bytes(), peak_bytes);

        for _ in 0..(crate::scene::SCENE_BUFFER_SHRINK_FRAMES - 1) {
            tree.insert(bounds(0.0, 0.0, 10.0, 10.0), quad, shadow);
            tree.clear();
        }
        assert_eq!(tree.allocated_bytes(), peak_bytes);

        tree.insert(bounds(0.0, 0.0, 10.0, 10.0), quad, shadow);
        tree.clear();
        assert!(tree.allocated_bytes() < peak_bytes / 4);
    }
}
