use crate::{
    AbsoluteLength, Along as _, App, Axis, Bounds, DefiniteLength, Edges, GridTemplate, Length,
    Pixels, Point, Size, Style, Window,
    element::PathHash,
    size,
    util::{
        round_half_toward_zero, round_stroke_to_device_pixel, round_to_device_pixel,
        scale_to_device_pixels,
    },
};
use gpui_util::collections::FxHashMap;
use slotmap::{DefaultKey, KeyData, SecondaryMap};
use smallvec::SmallVec;
use std::{any::Any, fmt::Debug, ops::Range};
use taffy::{
    ResolveOrZero as _, TaffyTree, TraversePartialTree as _,
    geometry::{Point as TaffyPoint, Rect as TaffyRect, Size as TaffySize},
    prelude::{max_content, min_content},
    style::AvailableSpace as TaffyAvailableSpace,
    tree::NodeId,
};

#[cfg(feature = "stacker")]
type StackSafe<T> = stacksafe::StackSafe<T>;
#[cfg(not(feature = "stacker"))]
type StackSafe<T> = T;

type NodeContext = StackSafe<Box<dyn Measure>>;

/// Lets a node hold any [`KeyedMeasure`] in a single allocation.
trait Measure: Any {
    /// `final_layout` is false when Taffy is only probing the node's size.
    fn measure(
        &mut self,
        known_dimensions: Size<Option<Pixels>>,
        available_space: Size<AvailableSpace>,
        final_layout: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> LeafMeasurement;
}

/// What a measure function found for a leaf node's content.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LeafMeasurement {
    pub size: Size<Pixels>,
    /// The distance from the top of the content to its first baseline, such as that of
    /// the first line of text. Flex items aligned with `items_baseline` line up on it.
    pub first_baseline: Option<Pixels>,
}

/// Replaces `previous` in place when it already holds a `KeyedMeasure<K, F>`, returning
/// whether `reuse` said its cached sizes still apply. Returns `Err((key, measure))` when
/// the node held a measure of a different type and needs a fresh allocation.
///
/// Unlike the rest of a layout request, this reads the node's context, which with the
/// `stacker` feature may only be done from a stack-safe function.
#[cfg_attr(feature = "stacker", stacksafe::stacksafe)]
fn replace_measure_in_place<K, F>(
    previous: &mut NodeContext,
    mut key: K,
    reuse: fn(&mut K, &mut K) -> bool,
    measure: F,
) -> Result<bool, (K, F)>
where
    K: 'static,
    F: FnMut(
            &K,
            Size<Option<Pixels>>,
            Size<AvailableSpace>,
            bool,
            &mut Window,
            &mut App,
        ) -> LeafMeasurement
        + 'static,
{
    let previous: &mut Box<dyn Measure> = previous;
    let Some(previous) = (&mut **previous as &mut dyn Any).downcast_mut::<KeyedMeasure<K, F>>()
    else {
        return Err((key, measure));
    };
    let reused = reuse(&mut key, &mut previous.key);
    previous.key = key;
    previous.measure = measure;
    Ok(reused)
}

fn box_measure<K, F>(key: K, measure: F) -> NodeContext
where
    K: 'static,
    F: FnMut(
            &K,
            Size<Option<Pixels>>,
            Size<AvailableSpace>,
            bool,
            &mut Window,
            &mut App,
        ) -> LeafMeasurement
        + 'static,
{
    let measure: Box<dyn Measure> = Box::new(KeyedMeasure { key, measure });
    #[cfg(feature = "stacker")]
    let measure = StackSafe::new(measure);
    measure
}

/// A measure function and the key describing what its measured size depends on.
struct KeyedMeasure<K, F> {
    key: K,
    measure: F,
}

impl<K, F> Measure for KeyedMeasure<K, F>
where
    K: 'static,
    F: FnMut(
            &K,
            Size<Option<Pixels>>,
            Size<AvailableSpace>,
            bool,
            &mut Window,
            &mut App,
        ) -> LeafMeasurement
        + 'static,
{
    fn measure(
        &mut self,
        known_dimensions: Size<Option<Pixels>>,
        available_space: Size<AvailableSpace>,
        final_layout: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> LeafMeasurement {
        (self.measure)(
            &self.key,
            known_dimensions,
            available_space,
            final_layout,
            window,
            cx,
        )
    }
}

pub(crate) struct TaffyLayoutEngine {
    taffy: TaffyTree,
    /// Kept outside of Taffy, whose context map hashes every access and marks a node dirty
    /// whenever its context is replaced.
    contexts: SecondaryMap<DefaultKey, NodeContext>,
    /// Keeps layout nodes alive from one frame to the next, so Taffy's layout cache can
    /// skip subtrees whose styles and children didn't change.
    cache: LayoutCache,
    absolute_layouts: FxHashMap<LayoutId, AbsoluteLayout>,
    layout_bounds_scratch_space: Vec<LayoutId>,
    frame_peak_scratch: usize,
    node_retention: BufferRetention,
    absolute_layouts_retention: BufferRetention,
    scratch_retention: BufferRetention,
}

/// Where a node ended up in window coordinates, computed from its ancestors' layouts.
#[derive(Clone, Copy)]
struct AbsoluteLayout {
    /// Pixel-snapped bounds in logical pixels.
    bounds: Bounds<Pixels>,
    /// Unrounded border-box top-left in device pixels, which children are placed from.
    outer_origin: Point<f32>,
}

/// Layout nodes requested by elements under one element ID path, in request order.
///
/// Elements without IDs are distinguished only by their order within the nearest ancestor
/// with one. Which node a request reuses only affects how much of Taffy's cache survives:
/// a reused node's style, children and measure function are always brought up to date.
#[derive(Default)]
struct LayoutScope {
    /// How many of `nodes` were requested in `frame`.
    requested: usize,
    frame: u64,
    nodes: SmallVec<[NodeId; 4]>,
}

struct CachedNode {
    /// The last frame the node was requested in.
    frame: u64,
    /// Compact per-node flags not represented on `taffy::style::Style`.
    flags: u8,
}

impl CachedNode {
    const IS_REPLACED: u8 = 1 << 0;
    const FRACTIONAL_X: u8 = 1 << 1;
    const FRACTIONAL_Y: u8 = 1 << 2;

    fn flags_for(request: LayoutRequest<'_>) -> u8 {
        let mut flags = 0;
        if request.is_replaced {
            flags |= Self::IS_REPLACED;
        }
        if is_fractional_along(request.style, Axis::Horizontal) {
            flags |= Self::FRACTIONAL_X;
        }
        if is_fractional_along(request.style, Axis::Vertical) {
            flags |= Self::FRACTIONAL_Y;
        }
        flags
    }

    fn is_replaced(&self) -> bool {
        self.flags & Self::IS_REPLACED != 0
    }

    fn is_fractional_along(&self, axis: Axis) -> bool {
        let bit = match axis {
            Axis::Horizontal => Self::FRACTIONAL_X,
            Axis::Vertical => Self::FRACTIONAL_Y,
        };
        self.flags & bit != 0
    }
}

struct LayoutCache {
    scopes: FxHashMap<PathHash, LayoutScope>,
    /// Scopes requested for the first time during the current frame.
    requested_scopes: Vec<PathHash>,
    nodes: SecondaryMap<DefaultKey, CachedNode>,
    /// Nodes no element requested last frame, detached from the tree. A request that
    /// misses reuses one before allocating, and those still unused at the end of this
    /// frame are removed.
    free_nodes: Vec<NodeId>,
    scopes_retention: BufferRetention,
    requested_scopes_retention: BufferRetention,
    free_nodes_retention: BufferRetention,
    frame: u64,
    /// Scale factor Taffy's cached device-pixel styles and measurements were computed at.
    scale_factor: Option<f32>,
}

impl Default for LayoutCache {
    fn default() -> Self {
        Self {
            scopes: FxHashMap::default(),
            requested_scopes: Vec::new(),
            nodes: SecondaryMap::new(),
            free_nodes: Vec::new(),
            scopes_retention: BufferRetention::default(),
            requested_scopes_retention: BufferRetention::default(),
            free_nodes_retention: BufferRetention::default(),
            frame: 1,
            scale_factor: None,
        }
    }
}

const LAYOUT_BUFFER_SHRINK_DIVISOR: usize = 4;
const LAYOUT_BUFFER_SHRINK_FRAMES: u32 = 64;
const MAX_IDLE_LAYOUT_BUFFER_BYTES: usize = 16 * 1024;
const MIN_TAFFY_NODE_CAPACITY: usize = 64;

#[derive(Default)]
struct BufferRetention {
    low_usage_frames: u32,
    peak_low_usage: usize,
}

impl BufferRetention {
    fn reset(&mut self) {
        self.low_usage_frames = 0;
        self.peak_low_usage = 0;
    }

    fn shrink_target(
        &mut self,
        capacity: usize,
        used: usize,
        min_capacity: usize,
    ) -> Option<usize> {
        if capacity > min_capacity && used <= capacity / LAYOUT_BUFFER_SHRINK_DIVISOR {
            self.peak_low_usage = self.peak_low_usage.max(used);
            self.low_usage_frames += 1;
            if self.low_usage_frames >= LAYOUT_BUFFER_SHRINK_FRAMES {
                let target = self.peak_low_usage.saturating_mul(2);
                self.reset();
                if target <= capacity / 2 {
                    return Some(target);
                }
            }
        } else {
            self.reset();
        }
        None
    }
}

fn shrink_vec<T>(vec: &mut Vec<T>, retention: &mut BufferRetention, used: usize) {
    let min_capacity = MAX_IDLE_LAYOUT_BUFFER_BYTES / size_of::<T>().max(1);
    if let Some(target) = retention.shrink_target(vec.capacity(), used, min_capacity) {
        vec.shrink_to(target);
    }
}

fn shrink_map<K: Eq + std::hash::Hash, V>(
    map: &mut FxHashMap<K, V>,
    retention: &mut BufferRetention,
    used: usize,
) {
    let min_capacity = MAX_IDLE_LAYOUT_BUFFER_BYTES / size_of::<(K, V)>().max(1);
    if let Some(target) = retention.shrink_target(map.capacity(), used, min_capacity) {
        map.shrink_to(target);
    }
}

fn new_taffy_tree(capacity: usize) -> TaffyTree {
    let mut taffy = TaffyTree::with_capacity(capacity);
    taffy.disable_rounding();
    taffy
}

fn node_key(id: NodeId) -> DefaultKey {
    KeyData::from_ffi(id.into()).into()
}

const EXPECT_MESSAGE: &str = "we should avoid taffy layout errors by construction if possible";

impl TaffyLayoutEngine {
    pub(crate) fn new() -> Self {
        TaffyLayoutEngine {
            taffy: new_taffy_tree(16),
            contexts: SecondaryMap::new(),
            cache: LayoutCache::default(),
            absolute_layouts: FxHashMap::default(),
            layout_bounds_scratch_space: Vec::new(),
            frame_peak_scratch: 0,
            node_retention: BufferRetention::default(),
            absolute_layouts_retention: BufferRetention::default(),
            scratch_retention: BufferRetention::default(),
        }
    }

    /// Drops every layout node kept from earlier frames, so the next frame builds its
    /// tree from scratch.
    pub(crate) fn clear_layout_cache(&mut self) {
        self.taffy = new_taffy_tree(0);
        self.contexts = SecondaryMap::new();
        self.cache = LayoutCache::default();
        self.absolute_layouts = FxHashMap::default();
        self.layout_bounds_scratch_space = Vec::new();
        self.frame_peak_scratch = 0;
        self.node_retention.reset();
        self.absolute_layouts_retention.reset();
        self.scratch_retention.reset();
    }

    /// Clears the layout cache when the window's scale factor changes. Taffy stores styles
    /// and measured leaf sizes in device pixels, so none of the cached layouts apply at a
    /// different scale factor.
    pub(crate) fn clear_if_scale_factor_changed(&mut self, scale_factor: f32) {
        if self
            .cache
            .scale_factor
            .is_some_and(|previous| previous != scale_factor)
        {
            self.clear_layout_cache();
        }
        self.cache.scale_factor = Some(scale_factor);
    }

    #[cfg(test)]
    pub(crate) fn node_count(&self) -> usize {
        self.taffy.total_node_count()
    }

    /// Ends a full frame: nodes that weren't requested during it are evicted.
    pub(crate) fn clear(&mut self) {
        self.cache
            .evict_unrequested(&mut self.taffy, &mut self.contexts, None);
        self.finish_frame();
    }

    /// Ends a frame where reused cached views kept their layout nodes: evicts only
    /// unrequested nodes from scopes requested this frame or explicitly dropped.
    pub(crate) fn clear_dropping(&mut self, dropped: &[PathHash]) {
        self.cache
            .evict_unrequested(&mut self.taffy, &mut self.contexts, Some(dropped));
        self.finish_frame();
    }

    fn finish_frame(&mut self) {
        let absolute_used = self.absolute_layouts.len();
        self.absolute_layouts.clear();
        shrink_map(
            &mut self.absolute_layouts,
            &mut self.absolute_layouts_retention,
            absolute_used,
        );

        let scratch_used = self.frame_peak_scratch;
        self.frame_peak_scratch = 0;
        shrink_vec(
            &mut self.layout_bounds_scratch_space,
            &mut self.scratch_retention,
            scratch_used,
        );

        // `TaffyTree` and `SecondaryMap` never shrink their slot arrays in place, so
        // rebuild them once live node counts stay low across the hysteresis window.
        let live_nodes = self.taffy.total_node_count();
        let node_capacity = self.cache.nodes.capacity().max(self.contexts.capacity());
        if let Some(raw_target) =
            self.node_retention
                .shrink_target(node_capacity, live_nodes, MIN_TAFFY_NODE_CAPACITY)
        {
            let target = if raw_target == 0 {
                0
            } else {
                raw_target.max(MIN_TAFFY_NODE_CAPACITY)
            };
            if target <= node_capacity / 2 {
                self.taffy = new_taffy_tree(target);
                self.contexts = SecondaryMap::new();
                self.cache.compact_nodes(target);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn node_capacity(&self) -> usize {
        self.cache.nodes.capacity().max(self.contexts.capacity())
    }

    #[cfg(test)]
    pub(crate) fn aux_allocated_bytes(&self) -> usize {
        self.absolute_layouts.capacity() * size_of::<(LayoutId, AbsoluteLayout)>()
            + self.layout_bounds_scratch_space.capacity() * size_of::<LayoutId>()
            + self.cache.scopes.capacity() * size_of::<(PathHash, LayoutScope)>()
            + self.cache.requested_scopes.capacity() * size_of::<PathHash>()
            + self.cache.free_nodes.capacity() * size_of::<NodeId>()
    }

    pub(crate) fn requested_scope_count(&self) -> usize {
        self.cache.requested_scopes.len()
    }

    pub(crate) fn request_layout(
        &mut self,
        scope: PathHash,
        style: &Style,
        rem_size: Pixels,
        scale_factor: f32,
        children: &[LayoutId],
    ) -> LayoutId {
        let id = self.acquire_node(scope, style.into(), rem_size, scale_factor, children);
        if self.contexts.remove(node_key(id)).is_some() {
            self.taffy.mark_dirty(id).expect(EXPECT_MESSAGE);
        }
        id.into()
    }

    /// See [`Window::request_keyed_measure`].
    pub(crate) fn request_keyed_measure<K, F>(
        &mut self,
        scope: PathHash,
        style: LayoutRequest<'_>,
        rem_size: Pixels,
        scale_factor: f32,
        key: K,
        reuse: fn(&mut K, &mut K) -> bool,
        measure: F,
    ) -> LayoutId
    where
        K: 'static,
        F: FnMut(
                &K,
                Size<Option<Pixels>>,
                Size<AvailableSpace>,
                bool,
                &mut Window,
                &mut App,
            ) -> LeafMeasurement
            + 'static,
    {
        let id = self.acquire_node(scope, style, rem_size, scale_factor, &[]);
        let key_id = node_key(id);
        // A measure that measures the same as the node's previous one keeps the sizes
        // Taffy cached from it; any other must invalidate them. Updating a same-type
        // context in place avoids allocating and freeing a Box on steady-state frames.
        let reused = if let Some(previous) = self.contexts.get_mut(key_id) {
            match replace_measure_in_place(previous, key, reuse, measure) {
                Ok(reused) => reused,
                Err((key, measure)) => {
                    *previous = box_measure(key, measure);
                    false
                }
            }
        } else {
            self.contexts.insert(key_id, box_measure(key, measure));
            false
        };
        if !reused {
            self.taffy.mark_dirty(id).expect(EXPECT_MESSAGE);
        }
        id.into()
    }

    fn acquire_node(
        &mut self,
        scope: PathHash,
        style: LayoutRequest<'_>,
        rem_size: Pixels,
        scale_factor: f32,
        children: &[LayoutId],
    ) -> NodeId {
        // This is safe because LayoutId is repr(transparent) to taffy::tree::NodeId.
        let children = LayoutId::to_taffy_slice(children);
        let taffy = &mut self.taffy;
        let cache = &mut self.cache;
        let wraps_fractions = cache.wraps_fractions(style.style, children);

        let frame = cache.frame;
        let scope_hash = scope;
        let scope = cache.scopes.entry(scope_hash).or_default();
        if scope.frame != frame {
            scope.frame = frame;
            scope.requested = 0;
            cache.requested_scopes.push(scope_hash);
        }
        let ordinal = scope.requested;
        scope.requested += 1;
        let (id, children_changed) = if let Some(&id) = scope.nodes.get(ordinal) {
            let node = &mut cache.nodes[node_key(id)];
            debug_assert_ne!(
                node.frame, frame,
                "layout node requested twice in one frame"
            );
            let old_is_replaced = node.is_replaced();
            node.flags = CachedNode::flags_for(style);
            if !taffy_style_matches(
                taffy.style(id).expect(EXPECT_MESSAGE),
                style,
                wraps_fractions,
                rem_size,
                scale_factor,
            ) {
                let taffy_style = to_taffy_style(style, wraps_fractions, rem_size, scale_factor);
                taffy.set_style(id, taffy_style).expect(EXPECT_MESSAGE);
            } else if old_is_replaced != style.is_replaced {
                // `is_replaced` alters how `compute_layout` resolves available space
                // even when explicit dimensions produce the same Taffy style.
                taffy.mark_dirty(id).expect(EXPECT_MESSAGE);
            }
            (id, !taffy.child_ids(id).eq(children.iter().copied()))
        } else {
            let taffy_style = to_taffy_style(style, wraps_fractions, rem_size, scale_factor);
            let flags = CachedNode::flags_for(style);
            let id = if let Some(id) = cache.free_nodes.pop() {
                taffy.set_style(id, taffy_style).expect(EXPECT_MESSAGE);
                cache.nodes[node_key(id)].flags = flags;
                id
            } else {
                let id = taffy.new_leaf(taffy_style).expect(EXPECT_MESSAGE);
                cache
                    .nodes
                    .insert(node_key(id), CachedNode { frame, flags });
                id
            };
            scope.nodes.push(id);
            (id, !children.is_empty())
        };

        cache.nodes[node_key(id)].frame = frame;
        if children_changed {
            // Unlike `new_with_children`, this detaches children from their previous parents.
            taffy.set_children(id, children).expect(EXPECT_MESSAGE);
            // A child may have been measured as a root before its parent was requested.
            if !self.absolute_layouts.is_empty() {
                for &child in children {
                    self.invalidate_absolute_layout(child.into());
                }
            }
        }
        id
    }

    /// Treats any `auto` dimension of the given node's style as filling `size`.
    ///
    /// This is applied to window roots before layout so they behave like the
    /// root element on the web, which stretches to fill the initial containing
    /// block (the viewport) unless given an explicit size. The node's margins are
    /// kept inside `size`. Explicitly styled dimensions are preserved.
    ///
    /// If the node has an aspect ratio and one explicit dimension, those determine
    /// the other dimension instead.
    pub(crate) fn stretch_auto_size_to_fill(
        &mut self,
        id: LayoutId,
        size: Size<Pixels>,
        scale_factor: f32,
    ) {
        let style = self.taffy.style(id.0).expect(EXPECT_MESSAGE);
        let stretch_width = style.size.width.is_auto();
        let stretch_height = style.size.height.is_auto();
        if !stretch_width && !stretch_height {
            return;
        }
        if stretch_width != stretch_height && style.aspect_ratio.is_some() {
            return;
        }
        let mut style = style.clone();
        let size = size.map(|length| round_to_device_pixel(length.0, scale_factor));
        let margin = style.margin.resolve_or_zero(Some(size.width), |_, _| 0.0);
        if stretch_width {
            let width = size.width - margin.left - margin.right;
            style.size.width = taffy::style::Dimension::length(width.max(0.0));
        }
        if stretch_height {
            let height = size.height - margin.top - margin.bottom;
            style.size.height = taffy::style::Dimension::length(height.max(0.0));
        }
        self.taffy.set_style(id.0, style).expect(EXPECT_MESSAGE);
    }

    // Used to understand performance
    #[allow(dead_code)]
    fn count_all_children(&self, parent: LayoutId) -> anyhow::Result<u32> {
        let mut count = 0;

        for child in self.taffy.children(parent.0)? {
            // Count this child.
            count += 1;

            // Count all of this child's children.
            count += self.count_all_children(LayoutId(child))?
        }

        Ok(count)
    }

    // Used to understand performance
    #[allow(dead_code)]
    fn max_depth(&self, depth: u32, parent: LayoutId) -> anyhow::Result<u32> {
        println!(
            "{parent:?} at depth {depth} has {} children",
            self.taffy.child_count(parent.0)
        );

        let mut max_child_depth = 0;

        for child in self.taffy.children(parent.0)? {
            max_child_depth = std::cmp::max(max_child_depth, self.max_depth(0, LayoutId(child))?);
        }

        Ok(depth + 1 + max_child_depth)
    }

    // Used to understand performance
    #[allow(dead_code)]
    fn get_edges(&self, parent: LayoutId) -> anyhow::Result<Vec<(LayoutId, LayoutId)>> {
        let mut edges = Vec::new();

        for child in self.taffy.children(parent.0)? {
            edges.push((parent, LayoutId(child)));

            edges.extend(self.get_edges(LayoutId(child))?);
        }

        Ok(edges)
    }

    #[cfg_attr(feature = "stacker", stacksafe::stacksafe)]
    pub(crate) fn compute_layout(
        &mut self,
        id: LayoutId,
        available_space: Size<AvailableSpace>,
        window: &mut Window,
        cx: &mut App,
    ) {
        // Leaving this here until we have a better instrumentation approach.
        // println!("Laying out {} children", self.count_all_children(id)?);
        // println!("Max layout depth: {}", self.max_depth(0, id)?);

        // Output the edges (branches) of the tree in Mermaid format for visualization.
        // println!("Edges:");
        // for (a, b) in self.get_edges(id)? {
        //     println!("N{} --> N{}", u64::from(a), u64::from(b));
        // }
        //

        // A node computed as a root may still be attached to a parent from an earlier
        // frame that no element requested in this one. Its layout must not be relative to
        // that parent.
        let cache = &self.cache;
        if let Some(parent) = self.taffy.parent(id.0)
            && cache
                .nodes
                .get(node_key(parent))
                .is_none_or(|node| node.frame != cache.frame)
        {
            self.taffy.remove_child(parent, id.0).expect(EXPECT_MESSAGE);
        }

        self.invalidate_absolute_layout(id);

        let scale_factor = window.scale_factor();

        let transform = |v: AvailableSpace| match v {
            AvailableSpace::Definite(pixels) => {
                AvailableSpace::Definite(Pixels(scale_to_device_pixels(pixels.0, scale_factor)))
            }
            AvailableSpace::MinContent => AvailableSpace::MinContent,
            AvailableSpace::MaxContent => AvailableSpace::MaxContent,
        };
        let available_space = size(
            transform(available_space.width),
            transform(available_space.height),
        );

        let nodes = &self.cache.nodes;
        let contexts = &mut self.contexts;
        self.taffy
            .compute_layout_with_measure(
                id.into(),
                available_space.into(),
                |input, id, _, style| {
                    let node_context = contexts.get_mut(node_key(id));
                    let mut first_baseline = None;
                    let mut output = taffy::compute_leaf_layout(
                        input,
                        style,
                        |_, _| 0.0,
                        |known_dimensions, available_space| {
                            let Some(node_context) = node_context else {
                                return taffy::geometry::Size::default();
                            };

                            let insets = nodes[node_key(id)]
                                .is_replaced()
                                .then(|| replaced_element_insets(style, input.parent_size.width));
                            let available_space = if let Some(insets) = insets {
                                replaced_element_space(&input, available_space, insets)
                            } else {
                                available_space
                            };
                            let to_logical = |d| logical_measurement_limit(d, scale_factor);
                            // На заданной оси используем доступное место с учётом
                            // того, измеряет элемент содержимое или внешнюю рамку.
                            let known_size =
                                |known: Option<f32>, available: TaffyAvailableSpace| {
                                    known.and(available.into_option()).map(to_logical)
                                };
                            let known_dimensions = Size {
                                width: known_size(known_dimensions.width, available_space.width),
                                height: known_size(known_dimensions.height, available_space.height),
                            };

                            let available_space: Size<AvailableSpace> = available_space.into();
                            let untransform = |ev: AvailableSpace| match ev {
                                AvailableSpace::Definite(pixels) => {
                                    AvailableSpace::Definite(to_logical(pixels.0))
                                }
                                AvailableSpace::MinContent => AvailableSpace::MinContent,
                                AvailableSpace::MaxContent => AvailableSpace::MaxContent,
                            };
                            let available_space = size(
                                untransform(available_space.width),
                                untransform(available_space.height),
                            );

                            let final_layout = input.run_mode == taffy::RunMode::PerformLayout;
                            let LeafMeasurement {
                                size,
                                first_baseline: measured_baseline,
                            } = node_context.measure(
                                known_dimensions,
                                available_space,
                                final_layout,
                                window,
                                cx,
                            );
                            first_baseline = measured_baseline
                                .map(|baseline| round_to_device_pixel(baseline.0, scale_factor));
                            let measured: TaffySize<f32> =
                                snap_measured_size_to_device_pixels(size, scale_factor).into();
                            if let Some(insets) = insets {
                                (measured - insets).map(|d| d.max(0.))
                            } else {
                                measured
                            }
                        },
                    );
                    // The measured content starts below the node's top padding and border.
                    let inset = |edge: taffy::style::LengthPercentage| {
                        edge.resolve_or_zero(input.parent_size.width, |_, _| 0.0)
                    };
                    let content_top = inset(style.padding.top) + inset(style.border.top);
                    output.baselines.first = first_baseline.map(|baseline| content_top + baseline);
                    output
                },
            )
            .expect(EXPECT_MESSAGE);
    }

    // Pixel snapping
    //
    // Painting primitives at non-integer pixel coordinates produces blurry
    // output. Pixel snapping converts layout coordinates into integer
    // device-pixel coordinates so painted edges land exactly on physical
    // pixel boundaries.
    //
    // Non-integer coordinates can arise for several reasons, including:
    //   - flex distribution, percentages, centering, and text measurement
    //     can produce fractional element sizes and positions;
    //   - at fractional scale factors (for example 125% or 150%), integer
    //     logical-pixel values can map to non-integer device-pixel values.
    //
    // We pixel-snap by rounding in device-pixel space, after multiplying
    // by `scale_factor`, so that snapping targets physical pixels. Bounds
    // are divided by `scale_factor` before being returned to GPUI.
    //
    // Midpoints are rounded toward zero. This is a stylistic choice: a
    // 1-logical-pixel line at 150% scale should render as 1 dp rather than
    // 2 dp.
    //
    // Pixel snapping is done in two phases:
    //
    //  1. Pre-layout metric snapping. Before Taffy computes layout, all
    //     authored absolute lengths are rounded in `to_taffy`. This
    //     includes borders, padding, gaps, and explicit sizes.
    //     Custom-measured leaf nodes have their measured sizes rounded up
    //     to integer device-pixel lengths.
    //
    //  2. Post-layout edge snapping. After Taffy resolves the tree, layout
    //     relationships such as flex shares, grid tracks, percentages, and
    //     centering can produce new fractional edge positions. Boxes now
    //     have edges in absolute coordinates, and snapping must decide
    //     where those edges land on the device-pixel grid.
    //
    // Ideally, post-layout snapping would satisfy:
    //
    //  - Edge closure. Two raw layout edges at the same absolute position
    //    should snap to the same pixel column.
    //  - Translation stability. A component's internal geometry should not
    //    change when it moves to a new absolute position.
    //
    // These goals are in tension because rounding is not associative.
    // The simple local schemes make different tradeoffs:
    //
    //  - Absolute edge rounding gives each window coordinate one answer,
    //    so coincident edges always close globally. But a span's snapped
    //    length is `round(far) - round(near)`, which may change by 1 dp
    //    as its absolute origin moves.
    //
    //  - Parent-relative edge rounding rounds each child inside its
    //    parent's coordinate space. This guarantees translation stability,
    //    but a shared edge reached through different parents can
    //    accumulate different rounding, causing non-closure between
    //    cousins.
    //
    //  - Length rounding rounds each width, height, and thickness
    //    independently and then places boxes from those rounded lengths.
    //    Sizes stay stable under translation, but neighboring boxes derive
    //    their shared boundary from different sources, so closure is not
    //    guaranteed.
    //
    // We apply absolute edge rounding for each element's outer box in
    // post-layout rounding to preserve closure. Absolute border and padding
    // lengths keep their pre-layout snapped values regardless of position.
    //
    // The distance between snapped edges can nevertheless differ from
    // the resolved padding by a device pixel. For example, -0.5 and 1.5
    // snap to 0 and 1. Scroll containers and lists use these distances
    // so their content bounds agree with the snapped positions of children.

    pub(crate) fn layout_bounds(&mut self, id: LayoutId, scale_factor: f32) -> Bounds<Pixels> {
        self.absolute_layout(id, scale_factor).bounds
    }

    pub(crate) fn content_layout(
        &mut self,
        id: LayoutId,
        scale_factor: f32,
    ) -> (Bounds<Pixels>, Edges<bool>) {
        let outer_origin = self.absolute_layout(id, scale_factor).outer_origin;
        let layout = self.taffy.layout(id.into()).expect(EXPECT_MESSAGE);
        // Округляем края после применения обоих отступов, как для обычного дочернего элемента.
        let insets = layout.padding + layout.border;
        let origin = outer_origin
            + Point {
                x: insets.left,
                y: insets.top,
            };
        let size = Size::<f32>::from(layout.size - insets.sum_axes()).map(|length| length.max(0.));
        let padding = layout.padding;
        let negative_padding = Edges {
            top: padding.top < 0.,
            right: padding.right < 0.,
            bottom: padding.bottom < 0.,
            left: padding.left < 0.,
        };
        (
            Self::snap_absolute_bounds(origin, size, scale_factor),
            negative_padding,
        )
    }

    pub(crate) fn layout_is_hidden(&self, id: LayoutId) -> bool {
        self.taffy.style(id.into()).expect(EXPECT_MESSAGE).display == taffy::Display::None
    }

    pub(crate) fn snapped_padding(&mut self, id: LayoutId, scale_factor: f32) -> Edges<Pixels> {
        let origin = self.absolute_layout(id, scale_factor).outer_origin;
        let layout = self.taffy.layout(id.into()).expect(EXPECT_MESSAGE);
        let far = origin + Point::from(Size::from(layout.size));
        let padding = layout.padding;
        let span = |start, end| {
            Pixels((round_half_toward_zero(end) - round_half_toward_zero(start)) / scale_factor)
        };
        Edges {
            top: span(origin.y, origin.y + padding.top),
            right: span(far.x - padding.right, far.x),
            bottom: span(far.y - padding.bottom, far.y),
            left: span(origin.x, origin.x + padding.left),
        }
    }

    /// The distance from the snapped bottom right corner to that of the margin box.
    /// Negative margins don't shrink it, and an absolute element's margins don't count.
    pub(crate) fn snapped_end_margin(&mut self, id: LayoutId, scale_factor: f32) -> Size<Pixels> {
        let style = self.taffy.style(id.into()).expect(EXPECT_MESSAGE);
        if style.position == taffy::style::Position::Absolute {
            return Size::default();
        }
        let origin = self.absolute_layout(id, scale_factor).outer_origin;
        let layout = self.taffy.layout(id.into()).expect(EXPECT_MESSAGE);
        let far = origin + Point::from(Size::from(layout.size));
        let span = |edge: f32, margin: f32| {
            let end = round_half_toward_zero(edge + margin.max(0.));
            Pixels((end - round_half_toward_zero(edge)) / scale_factor)
        };
        Size {
            width: span(far.x, layout.margin.right),
            height: span(far.y, layout.margin.bottom),
        }
    }

    /// Border widths are snapped to device pixels before layout, so they only need unscaling.
    pub(crate) fn snapped_border(&self, id: LayoutId, scale_factor: f32) -> Edges<Pixels> {
        let border = self.taffy.layout(id.into()).expect(EXPECT_MESSAGE).border;
        Edges {
            top: Pixels(border.top / scale_factor),
            right: Pixels(border.right / scale_factor),
            bottom: Pixels(border.bottom / scale_factor),
            left: Pixels(border.left / scale_factor),
        }
    }

    /// The space reserved for scrollbars, which is also snapped to device pixels before layout.
    pub(crate) fn scrollbar_gutter(&self, id: LayoutId, scale_factor: f32) -> Size<Pixels> {
        let gutter = self
            .taffy
            .layout(id.into())
            .expect(EXPECT_MESSAGE)
            .scrollbar_size;
        Size {
            width: Pixels(gutter.width / scale_factor),
            height: Pixels(gutter.height / scale_factor),
        }
    }

    fn invalidate_absolute_layout(&mut self, id: LayoutId) {
        // Computing absolute bounds caches every ancestor, so an uncached node
        // cannot have a cached descendant.
        if self.absolute_layouts.remove(&id).is_none() || self.absolute_layouts.is_empty() {
            return;
        }
        let stack = &mut self.layout_bounds_scratch_space;
        stack.push(id);
        self.frame_peak_scratch = self.frame_peak_scratch.max(stack.len());
        while let Some(parent) = stack.pop() {
            for child in self.taffy.child_ids(parent.0).map(LayoutId::from) {
                if self.absolute_layouts.remove(&child).is_some() {
                    stack.push(child);
                }
            }
            self.frame_peak_scratch = self.frame_peak_scratch.max(stack.len());
        }
    }

    fn absolute_layout(&mut self, id: LayoutId, scale_factor: f32) -> AbsoluteLayout {
        if let Some(layout) = self.absolute_layouts.get(&id) {
            return *layout;
        }

        let layout = self.taffy.layout(id.into()).expect(EXPECT_MESSAGE);
        let layout_location = Point::from(layout.location);
        let layout_size = Size::from(layout.size);
        let outer_origin = match self.taffy.parent(id.0) {
            Some(parent_id) => {
                self.absolute_layout(parent_id.into(), scale_factor)
                    .outer_origin
                    + layout_location
            }
            None => layout_location,
        };

        let layout = AbsoluteLayout {
            bounds: Self::snap_absolute_bounds(outer_origin, layout_size, scale_factor),
            outer_origin,
        };
        self.absolute_layouts.insert(id, layout);
        layout
    }

    fn snap_absolute_bounds(
        origin: Point<f32>,
        size: Size<f32>,
        scale_factor: f32,
    ) -> Bounds<Pixels> {
        let far = origin + Point::from(size);
        let bounds = Bounds::from_corners(
            origin.map(round_half_toward_zero),
            far.map(round_half_toward_zero),
        );
        (bounds / scale_factor).map(Pixels)
    }
}

impl LayoutCache {
    fn wraps_fractions(&self, style: &Style, children: &[NodeId]) -> bool {
        let wraps = match style.flex_wrap {
            crate::FlexWrap::NoWrap => false,
            crate::FlexWrap::Wrap | crate::FlexWrap::WrapReverse => true,
        };
        let axis = main_axis(style.flex_direction);
        wraps
            && style.display == crate::Display::Flex
            && children.iter().any(|&child| {
                self.nodes
                    .get(node_key(child))
                    .is_some_and(|node| node.is_fractional_along(axis))
            })
    }

    fn compact_nodes(&mut self, target_nodes: usize) {
        self.nodes = SecondaryMap::with_capacity(target_nodes);
        self.scopes = FxHashMap::default();
        self.free_nodes = Vec::new();
        self.scopes_retention.reset();
        self.free_nodes_retention.reset();
    }

    fn evict_unrequested(
        &mut self,
        taffy: &mut TaffyTree,
        contexts: &mut SecondaryMap<DefaultKey, NodeContext>,
        dropped: Option<&[PathHash]>,
    ) {
        let mut peak_free_nodes = self.free_nodes.len();
        for id in self.free_nodes.drain(..) {
            self.nodes.remove(node_key(id));
            taffy.remove(id).expect(EXPECT_MESSAGE);
        }

        let frame = self.frame;
        let free_nodes = &mut self.free_nodes;
        match dropped {
            Some(dropped) => {
                for scope_hash in self.requested_scopes.iter().chain(dropped) {
                    let Some(scope) = self.scopes.get_mut(scope_hash) else {
                        continue;
                    };
                    let requested = if scope.frame == frame {
                        scope.requested
                    } else {
                        0
                    };
                    free_nodes.extend(scope.nodes.drain(requested..));
                    if requested == 0 {
                        self.scopes.remove(scope_hash);
                    }
                }
            }
            None => {
                self.scopes.retain(|_, scope| {
                    let requested = if scope.frame == frame {
                        scope.requested
                    } else {
                        0
                    };
                    free_nodes.extend(scope.nodes.drain(requested..));
                    requested > 0
                });
            }
        }
        let requested_scopes_used = self.requested_scopes.len();
        self.requested_scopes.clear();
        shrink_vec(
            &mut self.requested_scopes,
            &mut self.requested_scopes_retention,
            requested_scopes_used,
        );

        let scopes_used = self.scopes.len();
        shrink_map(&mut self.scopes, &mut self.scopes_retention, scopes_used);

        // Every node an element requested this frame had its children set to nodes also
        // requested this frame, so an unrequested node's parent is unrequested too (or it
        // has none). Clearing their children therefore detaches all of them without
        // touching the live tree. Measure functions can hold on to anything, so they're
        // dropped now rather than when the node is reused or removed.
        for &id in &self.free_nodes {
            contexts.remove(node_key(id));
            if taffy.child_count(id) > 0 {
                taffy.set_children(id, &[]).expect(EXPECT_MESSAGE);
            }
        }
        peak_free_nodes = peak_free_nodes.max(self.free_nodes.len());
        shrink_vec(
            &mut self.free_nodes,
            &mut self.free_nodes_retention,
            peak_free_nodes,
        );
        debug_assert!(self.free_nodes.iter().all(|&id| taffy.parent(id).is_none()));
        self.frame += 1;
    }
}

/// A unique identifier for a layout node, generated when requesting a layout from Taffy
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(transparent)]
pub struct LayoutId(NodeId);

impl LayoutId {
    fn to_taffy_slice(node_ids: &[Self]) -> &[taffy::NodeId] {
        // SAFETY: LayoutId is repr(transparent) to taffy::tree::NodeId.
        unsafe { std::mem::transmute::<&[LayoutId], &[taffy::NodeId]>(node_ids) }
    }
}

impl std::hash::Hash for LayoutId {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        u64::from(self.0).hash(state);
    }
}

impl From<NodeId> for LayoutId {
    fn from(node_id: NodeId) -> Self {
        Self(node_id)
    }
}

impl From<LayoutId> for NodeId {
    fn from(layout_id: LayoutId) -> NodeId {
        layout_id.0
    }
}

fn replaced_element_space(
    input: &taffy::LayoutInput,
    available: TaffySize<TaffyAvailableSpace>,
    insets: TaffySize<f32>,
) -> TaffySize<TaffyAvailableSpace> {
    // Stretch может подставить размер предка даже в known_dimensions.
    // Без размера родителя процент не вычисляется.
    let mut resolved = input.parent_size.map(|parent| parent.is_some());
    if input.sizing_mode == taffy::SizingMode::ContentSize {
        // В этом режиме Taffy игнорирует стиль и передаёт размер после flex-shrink.
        resolved = resolved
            .zip_map(input.known_dimensions, |has_parent, size| {
                has_parent && size.is_some()
            })
            .zip_map(input.known_dimensions_are_definite, |used, definite| {
                used && definite
            });
    }

    available
        .zip_map(insets, |space, inset| {
            space.map_definite_value(|d| d + inset)
        })
        .zip_map(resolved, |space, resolved| {
            if resolved {
                space
            } else {
                TaffyAvailableSpace::MaxContent
            }
        })
}

// Процентные отступы по обеим осям вычисляются от ширины родителя.
// Возвращаем те же отступы, которые Taffy вычел перед измерением содержимого.
fn replaced_element_insets(
    style: &taffy::style::Style,
    parent_width: Option<f32>,
) -> TaffySize<f32> {
    let padding = style.padding.resolve_or_zero(parent_width, |_, _| 0.);
    let border = style.border.resolve_or_zero(parent_width, |_, _| 0.);
    let gutter = |overflow| {
        if overflow == taffy::style::Overflow::Scroll {
            style.scrollbar_width
        } else {
            0.
        }
    };
    (padding + border).sum_axes()
        + TaffySize {
            width: gutter(style.overflow.y),
            height: gutter(style.overflow.x),
        }
}

// A leaf given the device pixels it requested must still fit. Division can
// round down (36 / 1.2 = 29.999998), even though 30 * 1.2 rounds to 36.
fn logical_measurement_limit(device: f32, scale_factor: f32) -> Pixels {
    let logical = device / scale_factor;
    let next = logical.next_up();
    Pixels(if next * scale_factor == device {
        next
    } else {
        logical
    })
}

fn snap_measured_size_to_device_pixels(size: Size<Pixels>, scale_factor: f32) -> Size<f32> {
    size.map(|d| {
        let logical = d.0.max(0.);
        let device = logical * scale_factor;
        // Conversely, returning the given limit must not request another
        // pixel when multiplication rounds up (27 / 1.2 * 1.2 = 27.000002).
        let floor = device.floor();
        if floor / scale_factor == logical {
            floor
        } else {
            device.ceil()
        }
    })
}

fn border_widths_to_taffy(
    widths: &Edges<AbsoluteLength>,
    rem_size: Pixels,
    scale_factor: f32,
) -> TaffyRect<taffy::style::LengthPercentage> {
    let snap = |w: &AbsoluteLength| {
        taffy::style::LengthPercentage::length(round_stroke_to_device_pixel(
            w.to_pixels(rem_size).0,
            scale_factor,
        ))
    };
    TaffyRect {
        top: snap(&widths.top),
        right: snap(&widths.right),
        bottom: snap(&widths.bottom),
        left: snap(&widths.left),
    }
}

trait ToTaffy<Output> {
    fn to_taffy(&self, rem_size: Pixels, scale_factor: f32) -> Output;
}

#[derive(Clone, Copy)]
pub(crate) struct LayoutRequest<'a> {
    pub style: &'a Style,
    /// Измерять внешнюю рамку и брать размер автоматической стороны из содержимого.
    pub is_replaced: bool,
}

impl<'a> From<&'a Style> for LayoutRequest<'a> {
    fn from(style: &'a Style) -> Self {
        Self {
            style,
            is_replaced: false,
        }
    }
}

fn to_grid_line(placement: &Range<crate::GridPlacement>) -> taffy::Line<taffy::GridPlacement> {
    taffy::Line {
        start: placement.start.into(),
        end: placement.end.into(),
    }
}

fn grid_template_track(min_size: crate::GridTemplateMinSize) -> taffy::TrackSizingFunction {
    use taffy::style_helpers::{fr, length, minmax};

    match min_size {
        // grid-template-*: repeat(<number>, minmax(0, 1fr));
        crate::GridTemplateMinSize::Zero => minmax(length(0.0_f32), fr(1.0_f32)),
        // grid-template-*: repeat(<number>, minmax(min-content, 1fr));
        crate::GridTemplateMinSize::MinContent => minmax(min_content(), fr(1.0_f32)),
        // grid-template-*: repeat(<number>, minmax(0, max-content))
        crate::GridTemplateMinSize::MaxContent => minmax(length(0.0_f32), max_content()),
    }
}

fn to_grid_repeat<T: taffy::style::CheapCloneStr>(
    unit: &Option<GridTemplate>,
) -> Vec<taffy::GridTemplateComponent<T>> {
    unit.map(|template| {
        vec![taffy::style_helpers::repeat(
            template.repeat,
            vec![grid_template_track(template.min_size)],
        )]
    })
    .unwrap_or_default()
}

fn grid_repeat_matches<T: taffy::style::CheapCloneStr>(
    existing: &[taffy::GridTemplateComponent<T>],
    unit: &Option<GridTemplate>,
) -> bool {
    match unit {
        None => existing.is_empty(),
        Some(template) => matches!(
            existing,
            [taffy::GridTemplateComponent::Repeat(rep)]
                if rep.count == taffy::RepetitionCount::Count(template.repeat)
                    && rep.tracks.as_slice() == [grid_template_track(template.min_size)]
                    && rep.line_names.is_empty()
        ),
    }
}

fn resolved_taffy_size(
    request: LayoutRequest<'_>,
    rem_size: Pixels,
    scale_factor: f32,
) -> TaffySize<taffy::style::Dimension> {
    let mut size: TaffySize<taffy::style::Dimension> =
        request.style.size.to_taffy(rem_size, scale_factor);
    if request.is_replaced {
        size = size.map(|axis| {
            if axis.is_auto() {
                taffy::style::Dimension::max_content()
            } else {
                axis
            }
        });
    }
    size
}

/// The gap between flex items. Fractional items that exactly fill a line of a wrapping
/// container, such as three thirds, can add up to slightly more than its size in `f32`,
/// and Taffy then moves the last one to another line. A slightly narrower gap absorbs that
/// error until Taffy does: <https://github.com/DioxusLabs/taffy/pull/1319>
fn gap_to_taffy(
    style: &Style,
    wraps_fractions: bool,
    rem_size: Pixels,
    scale_factor: f32,
) -> TaffySize<taffy::style::LengthPercentage> {
    // In device pixels. Sums of whole pixels and multiples of this power of two stay exact.
    const LINE_BREAK_TOLERANCE: f32 = 1. / 1024.;

    let mut gap = style.gap.to_taffy(rem_size, scale_factor);
    if !wraps_fractions {
        return gap;
    }
    let axis = main_axis(style.flex_direction);
    if let DefiniteLength::Absolute(length) = style.gap.along(axis) {
        let length: f32 = length.to_taffy(rem_size, scale_factor);
        let narrower = taffy::style::LengthPercentage::length(length - LINE_BREAK_TOLERANCE);
        match axis {
            Axis::Horizontal => gap.width = narrower,
            Axis::Vertical => gap.height = narrower,
        }
    }
    gap
}

/// Whether the size along `axis` is a fraction of the container. Absolute lengths and
/// measured content are whole device pixels, which add up exactly.
fn is_fractional_along(style: &Style, axis: Axis) -> bool {
    [
        style.size.along(axis),
        style.min_size.along(axis),
        style.max_size.along(axis),
        style.flex_basis,
    ]
    .into_iter()
    .any(|length| matches!(length, Length::Definite(DefiniteLength::Fraction(_))))
}

// Single source of truth for building and comparing `taffy::style::Style` so no
// field can affect layout without also being compared against the cached Taffy style.
macro_rules! taffy_style_fields {
    (
        ($request:ident, $style:ident, $wraps_fractions:ident, $rem_size:ident, $scale_factor:ident)
        direct {
            $($field:ident: $value:expr),* $(,)?
        }
        custom {
            $($cfield:ident: build = $build:expr, matches = $matches:expr),* $(,)?
        }
    ) => {
        fn to_taffy_style(
            $request: LayoutRequest<'_>,
            $wraps_fractions: bool,
            $rem_size: Pixels,
            $scale_factor: f32,
        ) -> taffy::style::Style {
            let $style = $request.style;
            taffy::style::Style {
                $($field: $value,)*
                $($cfield: $build,)*
                ..Default::default()
            }
        }

        fn taffy_style_matches(
            existing: &taffy::style::Style,
            $request: LayoutRequest<'_>,
            $wraps_fractions: bool,
            $rem_size: Pixels,
            $scale_factor: f32,
        ) -> bool {
            let $style = $request.style;
            true
                $(&& existing.$field == $value)*
                $(&& ($matches)(&existing.$cfield))*
        }
    };
}

taffy_style_fields! {
    (request, style, wraps_fractions, rem_size, scale_factor)
    direct {
        display: style.display.into(),
        overflow: style.overflow.into(),
        scrollbar_width: <AbsoluteLength as ToTaffy<f32>>::to_taffy(
            &style.scrollbar_width,
            rem_size,
            scale_factor,
        ),
        position: style.position.into(),
        inset: style.inset.to_taffy(rem_size, scale_factor),
        size: resolved_taffy_size(request, rem_size, scale_factor),
        min_size: style.min_size.to_taffy(rem_size, scale_factor),
        max_size: style.max_size.to_taffy(rem_size, scale_factor),
        // As in CSS, a ratio that isn't a positive number behaves as `auto`.
        aspect_ratio: style
            .aspect_ratio
            .filter(|ratio| ratio.is_finite() && *ratio > 0.0),
        margin: style.margin.to_taffy(rem_size, scale_factor),
        padding: style.padding.to_taffy(rem_size, scale_factor),
        border: border_widths_to_taffy(&style.border_widths, rem_size, scale_factor),
        align_items: style.align_items.map(Into::into).unwrap_or_default(),
        align_self: style.align_self.map(|x| x.into()),
        align_content: style.align_content.map(Into::into).unwrap_or_default(),
        justify_content: style.justify_content.map(Into::into).unwrap_or_default(),
        gap: gap_to_taffy(style, wraps_fractions, rem_size, scale_factor),
        flex_direction: style.flex_direction.into(),
        flex_wrap: style.flex_wrap.into(),
        flex_basis: style.flex_basis.to_taffy(rem_size, scale_factor),
        flex_grow: style.flex_grow,
        flex_shrink: style.flex_shrink,
        grid_row: style
            .grid_location
            .as_ref()
            .map(|location| to_grid_line(&location.row))
            .unwrap_or_default(),
        grid_column: style
            .grid_location
            .as_ref()
            .map(|location| to_grid_line(&location.column))
            .unwrap_or_default(),
    }
    custom {
        grid_template_rows:
            build = to_grid_repeat(&style.grid_rows),
            matches = |existing| grid_repeat_matches(existing, &style.grid_rows),
        grid_template_columns:
            build = to_grid_repeat(&style.grid_cols),
            matches = |existing| grid_repeat_matches(existing, &style.grid_cols),
    }
}

fn main_axis(direction: crate::FlexDirection) -> Axis {
    match direction {
        crate::FlexDirection::Row | crate::FlexDirection::RowReverse => Axis::Horizontal,
        crate::FlexDirection::Column | crate::FlexDirection::ColumnReverse => Axis::Vertical,
    }
}

impl ToTaffy<f32> for AbsoluteLength {
    fn to_taffy(&self, rem_size: Pixels, scale_factor: f32) -> f32 {
        round_to_device_pixel(self.to_pixels(rem_size).0, scale_factor)
    }
}

impl ToTaffy<taffy::style::LengthPercentageAuto> for Length {
    fn to_taffy(
        &self,
        rem_size: Pixels,
        scale_factor: f32,
    ) -> taffy::prelude::LengthPercentageAuto {
        match self {
            Length::Definite(length) => length.to_taffy(rem_size, scale_factor),
            Length::Auto => taffy::prelude::LengthPercentageAuto::auto(),
        }
    }
}

impl ToTaffy<taffy::style::Dimension> for Length {
    fn to_taffy(&self, rem_size: Pixels, scale_factor: f32) -> taffy::prelude::Dimension {
        match self {
            Length::Definite(length) => length.to_taffy(rem_size, scale_factor),
            Length::Auto => taffy::prelude::Dimension::auto(),
        }
    }
}

impl ToTaffy<taffy::style::LengthPercentage> for DefiniteLength {
    fn to_taffy(&self, rem_size: Pixels, scale_factor: f32) -> taffy::style::LengthPercentage {
        match self {
            DefiniteLength::Absolute(length) => length.to_taffy(rem_size, scale_factor),
            DefiniteLength::Fraction(fraction) => {
                taffy::style::LengthPercentage::percent(*fraction)
            }
        }
    }
}

impl ToTaffy<taffy::style::LengthPercentageAuto> for DefiniteLength {
    fn to_taffy(&self, rem_size: Pixels, scale_factor: f32) -> taffy::style::LengthPercentageAuto {
        match self {
            DefiniteLength::Absolute(length) => length.to_taffy(rem_size, scale_factor),
            DefiniteLength::Fraction(fraction) => {
                taffy::style::LengthPercentageAuto::percent(*fraction)
            }
        }
    }
}

impl ToTaffy<taffy::style::Dimension> for DefiniteLength {
    fn to_taffy(&self, rem_size: Pixels, scale_factor: f32) -> taffy::style::Dimension {
        match self {
            DefiniteLength::Absolute(length) => length.to_taffy(rem_size, scale_factor),
            DefiniteLength::Fraction(fraction) => taffy::style::Dimension::percent(*fraction),
        }
    }
}

impl ToTaffy<taffy::style::LengthPercentage> for AbsoluteLength {
    fn to_taffy(&self, rem_size: Pixels, scale_factor: f32) -> taffy::style::LengthPercentage {
        taffy::style::LengthPercentage::length(self.to_taffy(rem_size, scale_factor))
    }
}

impl ToTaffy<taffy::style::LengthPercentageAuto> for AbsoluteLength {
    fn to_taffy(&self, rem_size: Pixels, scale_factor: f32) -> taffy::style::LengthPercentageAuto {
        taffy::style::LengthPercentageAuto::length(self.to_taffy(rem_size, scale_factor))
    }
}

impl ToTaffy<taffy::style::Dimension> for AbsoluteLength {
    fn to_taffy(&self, rem_size: Pixels, scale_factor: f32) -> taffy::style::Dimension {
        taffy::style::Dimension::length(self.to_taffy(rem_size, scale_factor))
    }
}

impl<T, T2> From<TaffyPoint<T>> for Point<T2>
where
    T: Into<T2>,
    T2: Clone + Debug + Default + PartialEq,
{
    fn from(point: TaffyPoint<T>) -> Point<T2> {
        Point {
            x: point.x.into(),
            y: point.y.into(),
        }
    }
}

impl<T, T2> From<Point<T>> for TaffyPoint<T2>
where
    T: Into<T2> + Clone + Debug + Default + PartialEq,
{
    fn from(val: Point<T>) -> Self {
        TaffyPoint {
            x: val.x.into(),
            y: val.y.into(),
        }
    }
}

impl<T, U> ToTaffy<TaffySize<U>> for Size<T>
where
    T: ToTaffy<U> + Clone + Debug + Default + PartialEq,
{
    fn to_taffy(&self, rem_size: Pixels, scale_factor: f32) -> TaffySize<U> {
        TaffySize {
            width: self.width.to_taffy(rem_size, scale_factor),
            height: self.height.to_taffy(rem_size, scale_factor),
        }
    }
}

impl<T, U> ToTaffy<TaffyRect<U>> for Edges<T>
where
    T: ToTaffy<U> + Clone + Debug + Default + PartialEq,
{
    fn to_taffy(&self, rem_size: Pixels, scale_factor: f32) -> TaffyRect<U> {
        TaffyRect {
            top: self.top.to_taffy(rem_size, scale_factor),
            right: self.right.to_taffy(rem_size, scale_factor),
            bottom: self.bottom.to_taffy(rem_size, scale_factor),
            left: self.left.to_taffy(rem_size, scale_factor),
        }
    }
}

impl<T, U> From<TaffySize<T>> for Size<U>
where
    T: Into<U>,
    U: Clone + Debug + Default + PartialEq,
{
    fn from(taffy_size: TaffySize<T>) -> Self {
        Size {
            width: taffy_size.width.into(),
            height: taffy_size.height.into(),
        }
    }
}

impl<T, U> From<Size<T>> for TaffySize<U>
where
    T: Into<U> + Clone + Debug + Default + PartialEq,
{
    fn from(size: Size<T>) -> Self {
        TaffySize {
            width: size.width.into(),
            height: size.height.into(),
        }
    }
}

/// The space available for an element to be laid out in
#[derive(Copy, Clone, Default, Debug, Eq, PartialEq)]
pub enum AvailableSpace {
    /// The amount of space available is the specified number of pixels
    Definite(Pixels),
    /// The amount of space available is indefinite and the node should be laid out under a min-content constraint
    #[default]
    MinContent,
    /// The amount of space available is indefinite and the node should be laid out under a max-content constraint
    MaxContent,
}

impl AvailableSpace {
    /// Returns a `Size` with both width and height set to `AvailableSpace::MinContent`.
    ///
    /// This function is useful when you want to create a `Size` with the minimum content constraints
    /// for both dimensions.
    ///
    /// # Examples
    ///
    /// ```
    /// use gpui::AvailableSpace;
    /// let min_content_size = AvailableSpace::min_size();
    /// assert_eq!(min_content_size.width, AvailableSpace::MinContent);
    /// assert_eq!(min_content_size.height, AvailableSpace::MinContent);
    /// ```
    pub const fn min_size() -> Size<Self> {
        Size {
            width: Self::MinContent,
            height: Self::MinContent,
        }
    }
}

impl From<AvailableSpace> for TaffyAvailableSpace {
    fn from(space: AvailableSpace) -> TaffyAvailableSpace {
        match space {
            AvailableSpace::Definite(Pixels(value)) => TaffyAvailableSpace::Definite(value),
            AvailableSpace::MinContent => TaffyAvailableSpace::MinContent,
            AvailableSpace::MaxContent => TaffyAvailableSpace::MaxContent,
        }
    }
}

impl From<TaffyAvailableSpace> for AvailableSpace {
    fn from(space: TaffyAvailableSpace) -> AvailableSpace {
        match space {
            TaffyAvailableSpace::Definite(value) => AvailableSpace::Definite(Pixels(value)),
            TaffyAvailableSpace::MinContent => AvailableSpace::MinContent,
            TaffyAvailableSpace::MaxContent => AvailableSpace::MaxContent,
        }
    }
}

impl From<Pixels> for AvailableSpace {
    fn from(pixels: Pixels) -> Self {
        AvailableSpace::Definite(pixels)
    }
}

impl From<Size<Pixels>> for Size<AvailableSpace> {
    fn from(size: Size<Pixels>) -> Self {
        Size {
            width: AvailableSpace::Definite(size.width),
            height: AvailableSpace::Definite(size.height),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AnyElement, AnyWindowHandle, AppContext as _, Context, Element, ElementId, GlobalElementId,
        InspectorElementId, InteractiveElement as _, IntoElement, ParentElement as _, Render,
        Styled as _, StyledText, TestAppContext, TextAlign, TextLayout, container_query, div,
        point, px,
        randomized_element_tree::{RandomizedElementTree, RandomizedElementTreeConfig},
        relative, rems,
    };
    use proptest::prelude::*;
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };

    type Frame = Box<dyn Fn(&mut Window) -> AnyElement>;

    struct FrameView {
        frame: Rc<Cell<usize>>,
        frames: Rc<Vec<Frame>>,
    }

    impl Render for FrameView {
        fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            (self.frames[self.frame.get()])(window)
        }
    }

    /// Draws each frame in a window that keeps its layout nodes and in one that rebuilds
    /// them, checking that every element with a debug selector has the same bounds in
    /// both.
    fn assert_frames_match_uncached(cx: &mut TestAppContext, frames: Vec<Frame>) {
        assert_frames_match_uncached_with(cx, frames, |_| {}, |_| ());
    }

    /// Observes each frame after drawing it with retained and rebuilt layout nodes.
    fn assert_frames_match_uncached_with<T>(
        cx: &mut TestAppContext,
        frames: Vec<Frame>,
        mut before_cached: impl FnMut(&Window),
        mut after_draw: impl FnMut(&Window) -> T,
    ) -> Vec<[T; 2]> {
        let frames = Rc::new(frames);
        let frame = Rc::new(Cell::new(0));
        let windows = [false, true].map(|rebuild| {
            let frames = frames.clone();
            let frame = frame.clone();
            let window = cx.open_window(size(px(800.), px(600.)), move |_, _| FrameView {
                frame,
                frames,
            });
            (AnyWindowHandle::from(window), rebuild)
        });
        let mut observations = Vec::new();
        for index in 0..frames.len() {
            frame.set(index);
            let [cached, uncached] = windows.map(|(window, rebuild)| {
                cx.update_window(window, |_, window, cx| {
                    if rebuild {
                        window.clear_layout_cache();
                    } else {
                        before_cached(window);
                    }
                    window.refresh();
                    window.draw(cx).clear(cx);
                    let observation = after_draw(window);
                    let mut bounds = window
                        .rendered_frame
                        .debug_bounds
                        .iter()
                        .map(|(selector, bounds)| (selector.clone(), *bounds))
                        .collect::<Vec<_>>();
                    bounds.sort_by(|a, b| a.0.cmp(&b.0));
                    (bounds, observation)
                })
                .expect("window should remain open")
            });
            assert!(
                !uncached.0.is_empty(),
                "frame {index} has no debug selectors"
            );
            assert_eq!(cached.0, uncached.0, "frame {index}");
            observations.push([cached.1, uncached.1]);
        }
        observations
    }

    fn frame(render: impl Fn(&mut Window) -> AnyElement + 'static) -> Frame {
        Box::new(render)
    }

    /// A leaf whose size comes from its measure function, which captures it and is keyed
    /// by it.
    struct MeasuredLeaf {
        size: Size<Pixels>,
        measurements: Option<Rc<Cell<usize>>>,
    }

    impl MeasuredLeaf {
        fn new(size: Size<Pixels>) -> Self {
            Self {
                size,
                measurements: None,
            }
        }

        fn with_counter(size: Size<Pixels>, measurements: Rc<Cell<usize>>) -> Self {
            Self {
                size,
                measurements: Some(measurements),
            }
        }
    }

    impl Element for MeasuredLeaf {
        type RequestLayoutState = ();
        type PrepaintState = ();

        fn id(&self) -> Option<ElementId> {
            None
        }

        fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
            None
        }

        fn request_layout(
            &mut self,
            _: Option<&GlobalElementId>,
            _: Option<&InspectorElementId>,
            window: &mut Window,
            _: &mut App,
        ) -> (LayoutId, ()) {
            let measured = self.size;
            let measurements = self.measurements.clone();
            let layout_id = window.request_keyed_measured_layout(
                Style::default(),
                measured,
                move |_, _, _, _| {
                    if let Some(measurements) = &measurements {
                        measurements.set(measurements.get() + 1);
                    }
                    measured
                },
            );
            (layout_id, ())
        }

        fn prepaint(
            &mut self,
            _: Option<&GlobalElementId>,
            _: Option<&InspectorElementId>,
            _: Bounds<Pixels>,
            _: &mut (),
            _: &mut Window,
            _: &mut App,
        ) {
        }

        fn paint(
            &mut self,
            _: Option<&GlobalElementId>,
            _: Option<&InspectorElementId>,
            _: Bounds<Pixels>,
            _: &mut (),
            _: &mut (),
            _: &mut Window,
            _: &mut App,
        ) {
        }
    }

    #[crate::test]
    fn stretched_root_style_is_restored_when_its_node_is_reused(cx: &mut TestAppContext) {
        // Elements without IDs are matched by request order, and children request first,
        // so the second frame's child reuses the first frame's root node.
        assert_frames_match_uncached(
            cx,
            vec![
                frame(|_| div().debug_selector(|| "root".into()).into_any_element()),
                frame(|_| {
                    div()
                        .size(px(100.))
                        .child(div().debug_selector(|| "child".into()))
                        .into_any_element()
                }),
            ],
        );
    }

    #[crate::test]
    fn stretched_root_leaves_room_for_its_margin(cx: &mut TestAppContext) {
        let root = frame(|_| {
            div()
                .mt(px(10.))
                .mr(px(20.))
                .mb(px(30.))
                .ml(relative(0.05))
                .debug_selector(|| "root".into())
                .into_any_element()
        });
        assert_frames_match_uncached_with(
            cx,
            vec![root],
            |_| {},
            |window| {
                let bounds = window.rendered_frame.debug_bounds["root"];
                assert_eq!(bounds.origin, point(px(40.), px(10.)));
                assert_eq!(bounds.size, size(px(740.), px(560.)));
            },
        );
    }

    #[crate::test]
    fn root_with_one_explicit_dimension_keeps_its_aspect_ratio(cx: &mut TestAppContext) {
        let root_size = |cx: &mut TestAppContext, root: fn() -> crate::Div| {
            let window = cx.open_window(size(px(800.), px(600.)), move |_, _| FrameView {
                frame: Rc::default(),
                frames: Rc::new(vec![frame(move |_| {
                    root().debug_selector(|| "root".into()).into_any_element()
                })]),
            });
            window
                .update(cx, |_, window, _| {
                    window.rendered_frame.debug_bounds["root"].size
                })
                .unwrap()
        };

        assert_eq!(
            root_size(cx, || div().w_full().aspect_ratio(4.)),
            size(px(800.), px(200.))
        );
        assert_eq!(
            root_size(cx, || div().flex().h(px(100.)).aspect_square()),
            size(px(100.), px(100.))
        );
    }

    #[crate::test]
    fn root_is_detached_from_a_parent_no_longer_requested(cx: &mut TestAppContext) {
        // The second frame's root reuses the first frame's innermost node, whose parent
        // sat inside padding.
        assert_frames_match_uncached(
            cx,
            vec![
                frame(|_| {
                    div()
                        .p(px(10.))
                        .child(
                            div()
                                .p(px(7.))
                                .child(div().size(px(5.)).debug_selector(|| "leaf".into())),
                        )
                        .into_any_element()
                }),
                frame(|_| {
                    div()
                        .size(px(50.))
                        .debug_selector(|| "root".into())
                        .into_any_element()
                }),
            ],
        );
    }

    #[crate::test]
    fn parent_layout_updates_bounds_of_a_separately_measured_subtree(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let viewport = size(px(200.), px(200.));
        cx.draw(point(px(0.), px(0.)), viewport, |window, cx| {
            for attach_first in [false, true] {
                let mut style = Style::default();
                style.size.width = relative(1.).into();
                style.size.height = px(20.).into();
                let leaf = window.request_layout(style.clone(), [], cx);
                let subtree = window.request_layout(style, [leaf], cx);
                let attach = |window: &mut Window, cx: &mut App| {
                    let mut parent = Style::default();
                    parent.size.width = px(120.).into();
                    parent.padding = Edges::all(px(10.).into());
                    window.request_layout(parent, [subtree], cx)
                };
                let parent = attach_first.then(|| attach(window, cx));
                window.compute_layout(subtree, viewport.into(), cx);
                assert_eq!(window.layout_bounds(leaf).size.width, px(200.));

                let parent = parent.unwrap_or_else(|| attach(window, cx));
                window.compute_layout(parent, viewport.into(), cx);
                assert_eq!(
                    window.layout_bounds(leaf),
                    Bounds::new(point(px(10.), px(10.)), size(px(100.), px(20.))),
                    "attach_first = {attach_first}"
                );
            }
            div()
        });
    }

    #[crate::test]
    fn hidden_element_is_laid_out_again_when_shown(cx: &mut TestAppContext) {
        let with_child_shown = |shown: bool| {
            frame(move |_| {
                let mut child = div().size(px(20.)).debug_selector(|| "child".into());
                if !shown {
                    child.style().display = Some(crate::Display::None);
                }
                div()
                    .flex()
                    .child(div().debug_selector(|| "wrapper".into()).child(child))
                    .into_any_element()
            })
        };
        assert_frames_match_uncached(
            cx,
            vec![
                with_child_shown(false),
                with_child_shown(false),
                with_child_shown(true),
                with_child_shown(false),
                with_child_shown(true),
            ],
        );
    }

    #[crate::test]
    fn measured_leaf_is_measured_again_only_when_its_key_changes(cx: &mut TestAppContext) {
        let counter = Rc::new(Cell::new(0));
        let measured = |width: f32, height: f32| {
            let counter = counter.clone();
            frame(move |_| {
                div()
                    .flex()
                    .child(div().debug_selector(|| "wrapper".into()).child(
                        MeasuredLeaf::with_counter(size(px(width), px(height)), counter.clone()),
                    ))
                    .into_any_element()
            })
        };
        let measurements = assert_frames_match_uncached_with(
            cx,
            vec![
                measured(10., 10.),
                measured(10., 10.),
                measured(30., 20.),
                measured(30., 20.),
                measured(5., 40.),
            ],
            |_| counter.set(0),
            |_| counter.get(),
        );
        // Opening the window draws the first frame, so drawing it again measures nothing.
        let measured = measurements
            .iter()
            .map(|[count, _]| *count > 0)
            .collect::<Vec<_>>();
        assert_eq!(
            measured,
            [false, false, true, false, true],
            "measurements per frame: {measurements:?}"
        );
    }

    #[crate::test]
    fn known_width_of_a_measured_leaf_excludes_its_padding(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        cx.draw(
            point(px(0.), px(0.)),
            size(px(200.), px(200.)),
            |window, cx| {
                let mut style = Style::default();
                style.padding = Edges::all(px(10.).into());
                // Like wrapped text, the content is taller when it is narrower.
                let leaf = window.request_measured_layout(style, |known, available, _, _| {
                    let width = known.width.unwrap_or(match available.width {
                        AvailableSpace::Definite(width) => width,
                        AvailableSpace::MinContent | AvailableSpace::MaxContent => px(400.),
                    });
                    size(width, px(800. / width.0))
                });
                let mut style = Style::default();
                style.display = crate::Display::Flex;
                style.flex_direction = crate::FlexDirection::Column;
                style.size.width = px(100.).into();
                let column = window.request_layout(style, [leaf], cx);
                window.compute_layout(column, AvailableSpace::min_size(), cx);

                assert_eq!(window.layout_bounds(leaf).size, size(px(100.), px(30.)));
                div()
            },
        );
    }

    #[crate::test]
    fn rem_size_changes_resolve_lengths_again(cx: &mut TestAppContext) {
        let with_rem_size = |rem_size: f32| {
            frame(move |window| {
                window.set_rem_size(px(rem_size));
                div()
                    .flex()
                    .child(
                        div()
                            .w(rems(2.5))
                            .h(rems(1.25))
                            .debug_selector(|| "sized".into()),
                    )
                    .into_any_element()
            })
        };
        assert_frames_match_uncached(
            cx,
            vec![with_rem_size(16.), with_rem_size(13.), with_rem_size(13.)],
        );
    }

    #[crate::test]
    fn degenerate_aspect_ratio_behaves_as_auto(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        // What `width / height` yields when either or both of them are still zero, and a negative.
        let following_sibling_tops = [0., f32::INFINITY, f32::NAN, -1.].map(|ratio| {
            cx.draw(
                Default::default(),
                crate::size(px(100.), px(100.)),
                |_, _| {
                    div()
                        .w(px(100.))
                        .child(div().aspect_ratio(ratio).child(div().h(px(20.))))
                        .child(div().h(px(10.)).debug_selector(|| "below".into()))
                },
            );
            cx.debug_bounds("below").map(|bounds| bounds.origin.y)
        });
        assert_eq!(following_sibling_tops, [Some(px(20.)); 4]);
    }

    #[crate::test]
    fn element_ids_reused_by_different_elements(cx: &mut TestAppContext) {
        // One ID names a measured leaf, then nothing, then a container whose children
        // have no IDs, then a measured leaf again.
        let leaf = || {
            frame(|_| {
                div()
                    .flex()
                    .child(
                        div()
                            .id("reused")
                            .debug_selector(|| "reused".into())
                            .child(MeasuredLeaf::new(size(px(12.), px(9.)))),
                    )
                    .into_any_element()
            })
        };
        assert_frames_match_uncached(
            cx,
            vec![
                leaf(),
                frame(|_| {
                    div()
                        .flex()
                        .child(div().size(px(3.)).debug_selector(|| "other".into()))
                        .into_any_element()
                }),
                frame(|_| {
                    div()
                        .flex()
                        .child(
                            div()
                                .id("reused")
                                .flex_col()
                                .p(px(4.))
                                .debug_selector(|| "reused".into())
                                .child(div().size(px(20.)))
                                .child(div().size(px(8.)).debug_selector(|| "inner".into())),
                        )
                        .into_any_element()
                }),
                leaf(),
            ],
        );
    }

    #[crate::test]
    fn text_is_measured_again_only_when_it_changes(cx: &mut TestAppContext) {
        let text = |width: f32, text: &'static str, font_size: f32| {
            frame(move |_| {
                div()
                    .flex()
                    .child(
                        div()
                            .w(px(width))
                            .text_size(px(font_size))
                            .debug_selector(|| "wrapper".into())
                            .child(text),
                    )
                    .child(div().size(px(10.)).debug_selector(|| "sibling".into()))
                    .into_any_element()
            })
        };
        let short = "Some text";
        let same_length = "Same text";
        let long = "Some longer text that wraps in narrow parents";
        // Opening the window draws the first frame, so drawing it again measures nothing.
        let frames = [
            (text(200., short, 14.), false),
            (text(200., short, 14.), false),
            (text(200., same_length, 14.), true),
            (text(200., long, 14.), true),
            (text(200., long, 14.), false),
            (text(60., long, 14.), true),
            (text(60., long, 18.), true),
            (text(60., long, 18.), false),
            (text(200., long, 14.), true),
        ];
        let expected = frames
            .iter()
            .map(|(_, measured)| *measured)
            .collect::<Vec<_>>();
        let measurements = assert_frames_match_uncached_with(
            cx,
            frames.into_iter().map(|(frame, _)| frame).collect(),
            |_| {},
            |window| window.text_system().last_frame_wrapped_line_count(),
        );
        let measured = measurements
            .iter()
            .map(|[count, _]| *count > 0)
            .collect::<Vec<_>>();
        assert_eq!(
            measured, expected,
            "text measurements per frame: {measurements:?}"
        );
    }

    #[derive(Clone, Copy, Debug)]
    enum TextChange {
        Repeat,
        Move,
        Resize,
        Replace,
        ResizeFont,
        LineHeight,
        Align,
        Clamp,
        Ellipsis,
        Scale,
        Reset,
    }

    #[gpui::property_test]
    fn retained_text_matches_rebuilt_frames(
        cx: &mut TestAppContext,
        hold_layouts: bool,
        #[strategy = prop::collection::vec(prop::sample::select(vec![
            TextChange::Repeat, TextChange::Move, TextChange::Resize, TextChange::Replace,
            TextChange::ResizeFont, TextChange::LineHeight, TextChange::Align,
            TextChange::Clamp, TextChange::Ellipsis, TextChange::Scale, TextChange::Reset,
        ]), 3..8)]
        changes: Vec<TextChange>,
    ) {
        #[derive(Default, Clone, Copy)]
        struct Inputs {
            moved: bool,
            narrow: bool,
            replaced: bool,
            large: bool,
            tall: bool,
            align: TextAlign,
            clamp: bool,
            ellipsis: bool,
            scaled: bool,
        }

        let current = Rc::new(Cell::new(None));
        let mut inputs = Inputs::default();
        let mut frames = Vec::new();
        for change in std::iter::once(TextChange::Repeat).chain(changes) {
            match change {
                TextChange::Repeat => {}
                TextChange::Move => inputs.moved ^= true,
                TextChange::Resize => inputs.narrow ^= true,
                TextChange::Replace => inputs.replaced ^= true,
                TextChange::ResizeFont => inputs.large ^= true,
                TextChange::LineHeight => inputs.tall ^= true,
                TextChange::Align => {
                    inputs.align = match inputs.align {
                        TextAlign::Left => TextAlign::Center,
                        TextAlign::Center => TextAlign::Right,
                        TextAlign::Right => TextAlign::Left,
                    }
                }
                TextChange::Clamp => inputs.clamp ^= true,
                TextChange::Ellipsis => inputs.ellipsis ^= true,
                TextChange::Scale => inputs.scaled ^= true,
                TextChange::Reset => inputs = Inputs::default(),
            }
            let current = current.clone();
            frames.push(frame(move |window| {
                window.set_scale_factor(if inputs.scaled { 1.25 } else { 1. });
                let text = StyledText::new(if inputs.replaced {
                    "🙂 alpha beta\nnext"
                } else {
                    "abcd alpha beta\nnext"
                });
                current.set(Some(text.layout().clone()));
                let mut wrapper = div()
                    .debug_selector(|| "text".into())
                    .w(px(if inputs.narrow { 52. } else { 155. }))
                    .text_size(px(if inputs.large { 20. } else { 14. }))
                    .line_height(px(if inputs.tall { 28. } else { 19. }))
                    .text_align(inputs.align);
                if inputs.clamp {
                    wrapper = wrapper.line_clamp(2);
                }
                if inputs.ellipsis {
                    wrapper = wrapper.text_ellipsis();
                }
                div()
                    .p(px(if inputs.moved { 17. } else { 0. }))
                    .child(wrapper.child(text))
                    .into_any_element()
            }));
        }
        let snapshot = |layout: &TextLayout| {
            let text = layout.text();
            let positions = text
                .char_indices()
                .map(|(i, _)| i)
                .chain([text.len()])
                .map(|index| {
                    let position = layout.position_for_index(index).unwrap();
                    (position, layout.index_for_position(position))
                })
                .collect::<Vec<_>>();
            (
                text,
                layout.wrapped_text(),
                layout.bounds(),
                layout.line_height(),
                positions,
            )
        };
        let observations = assert_frames_match_uncached_with(
            cx,
            frames,
            |_| {},
            |_| {
                let layout = current.take().unwrap();
                (snapshot(&layout), hold_layouts.then_some(layout))
            },
        );
        for (ix, [(cached, retained), (rebuilt, _)]) in observations.into_iter().enumerate() {
            assert_eq!(cached, rebuilt, "frame {ix}");
            if let Some(retained) = retained {
                assert_eq!(snapshot(&retained), cached, "retained frame {ix}");
            }
        }
    }

    #[crate::test]
    fn text_fits_its_measured_width_at_fractional_scale(cx: &mut TestAppContext) {
        // The test font advances each digit by 0.6 em. At 1.2x the two
        // digits need exactly 36 and 27 device pixels, respectively.
        for (font_size, device_width) in [(25., 36.), (18.75, 27.)] {
            let label = frame(move |window| {
                window.set_scale_factor(1.2);
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .child(
                        div()
                            .debug_selector(|| "label".into())
                            .text_size(px(font_size))
                            .line_height(px(40.))
                            .child("15"),
                    )
                    .into_any_element()
            });
            assert_frames_match_uncached_with(
                cx,
                vec![label],
                |_| {},
                |window| {
                    let bounds = window.rendered_frame.debug_bounds["label"];
                    assert_eq!(bounds.size, size(px(device_width / 1.2), px(40.)));
                },
            );
        }
    }

    #[crate::test]
    fn items_that_fill_a_container_query_do_not_wrap(cx: &mut TestAppContext) {
        const SCALE: f32 = 1.75;
        // 62. / SCALE * SCALE is slightly less than 62.
        let items = frame(|window| {
            window.set_scale_factor(SCALE);
            let item = || div().w(px(31. / SCALE)).h(px(4.));
            div()
                .child(
                    container_query(move |_, _, _| {
                        div()
                            .flex()
                            .flex_wrap()
                            .child(item())
                            .child(item().debug_selector(|| "second".into()))
                    })
                    .w(px(62. / SCALE))
                    .h(px(40.)),
                )
                .into_any_element()
        });
        assert_frames_match_uncached_with(
            cx,
            vec![items],
            |_| {},
            |window| {
                let bounds = window.rendered_frame.debug_bounds["second"];
                assert_eq!(bounds.origin, point(px(31. / SCALE), px(0.)));
            },
        );
    }

    #[crate::test]
    fn fractions_that_fill_a_wrapping_container_stay_on_one_line(cx: &mut TestAppContext) {
        const LENGTHS: Range<u16> = 20..400;
        const COUNTS: [usize; 2] = [3, 6];

        let window = cx.open_window(size(px(800.), px(600.)), |_, _| FrameView {
            frame: Rc::default(),
            frames: Rc::new(vec![frame(|_| {
                let containers = LENGTHS.flat_map(|length| {
                    COUNTS.into_iter().flat_map(move |count| {
                        let fraction = relative(1. / count as f32);
                        let items = |name: &'static str| {
                            (0..count).map(move |index| {
                                div().size(px(10.)).debug_selector(move || {
                                    format!("{name}-{length}-{count}-{index}")
                                })
                            })
                        };
                        [
                            div()
                                .flex()
                                .flex_wrap()
                                .w(px(length.into()))
                                .children(items("row").map(|item| item.w(fraction))),
                            div()
                                .flex()
                                .flex_col()
                                .flex_wrap()
                                .h(px(length.into()))
                                .children(items("column").map(|item| item.h(fraction))),
                        ]
                    })
                });
                div().children(containers).into_any_element()
            })]),
        });

        for scale_factor in [1., 1.25, 1.5, 2.] {
            cx.simulate_window_scale_factor_change(window.into(), scale_factor);
            cx.run_until_parked();
            let bounds = window
                .update(cx, |_, window, _| {
                    window.rendered_frame.debug_bounds.clone()
                })
                .unwrap();
            for length in LENGTHS {
                for count in COUNTS {
                    let origin = |name, index: usize| {
                        bounds[format!("{name}-{length}-{count}-{index}").as_str()].origin
                    };
                    assert_eq!(
                        (origin("row", 0).y, origin("column", 0).x),
                        (origin("row", count - 1).y, origin("column", count - 1).x),
                        "{count} items in {length}px at {scale_factor}"
                    );
                }
            }
        }
    }

    #[test]
    fn measurement_limit_is_the_largest_size_that_fits() {
        for scale in [1., 1.2, 1.25, 1.3, 1.5, 1.75, 2.] {
            for device in 1..=4096 {
                let device = device as f32;
                let limit = logical_measurement_limit(device, scale);
                let measured = size(limit, px(limit.0.next_up()));
                let snapped = snap_measured_size_to_device_pixels(measured, scale);
                assert_eq!(snapped.width, device, "scale {scale}");
                assert_eq!(snapped.height, device + 1., "scale {scale}");
            }
        }
    }

    #[crate::test]
    fn measured_leaf_updates_when_scale_factor_changes(cx: &mut TestAppContext) {
        let at_scale = |scale_factor: f32| {
            frame(move |window| {
                window.set_scale_factor(scale_factor);
                div()
                    .flex()
                    .child(
                        div()
                            .debug_selector(|| "wrapper".into())
                            .child(MeasuredLeaf::new(size(px(100.), px(40.)))),
                    )
                    .into_any_element()
            })
        };
        assert_frames_match_uncached(cx, vec![at_scale(1.0), at_scale(2.0), at_scale(1.0)]);
    }

    #[crate::test]
    fn text_is_measured_again_when_fonts_are_added(cx: &mut TestAppContext) {
        let with_text = || {
            frame(|_| {
                div()
                    .flex()
                    .child(
                        div()
                            .w(px(200.))
                            .debug_selector(|| "wrapper".into())
                            .child("Some text"),
                    )
                    .into_any_element()
            })
        };
        let mut frame_index = 0;
        let measurements = assert_frames_match_uncached_with(
            cx,
            vec![with_text(), with_text(), with_text()],
            |window| {
                if frame_index == 1 {
                    window
                        .text_system()
                        .add_fonts(Vec::new())
                        .expect("noop text system accepts empty font list");
                }
                frame_index += 1;
            },
            |window| window.text_system().last_frame_wrapped_line_count(),
        );
        let measured = measurements
            .iter()
            .map(|[count, _]| *count > 0)
            .collect::<Vec<_>>();
        assert_eq!(
            measured,
            [false, true, false],
            "text measurements per frame: {measurements:?}"
        );
    }

    #[crate::test]
    fn evicted_nodes_do_not_accumulate_when_ids_change_every_frame(cx: &mut TestAppContext) {
        let window = cx.open_window(size(px(800.), px(600.)), |_, cx| {
            RandomizedElementTree::new_with_config(RandomizedElementTreeConfig::new(3, 64), cx)
        });
        let root = window.root(cx).expect("window should have a root");
        let mut node_counts = Vec::new();
        for _ in 0..20 {
            root.update(cx, |tree, cx| tree.churn_element_ids(cx));
            let node_count = cx
                .update_window(window.into(), |_, window, cx| {
                    window.draw(cx).clear(cx);
                    window.layout_node_count()
                })
                .expect("window should remain open");
            node_counts.push(node_count);
        }
        // Each frame's evicted nodes are kept for the next frame to reuse, and every node
        // a frame doesn't reuse is removed, so the tree stays the size of one frame.
        assert!(
            node_counts.windows(2).all(|pair| pair[0] == pair[1]),
            "{node_counts:?}"
        );
    }

    #[crate::test]
    fn baseline_aligned_items_align_the_first_line_of_their_text(cx: &mut TestAppContext) {
        struct Item {
            font_size: f32,
            line_height: f32,
            padding_top: f32,
        }
        let items = Rc::new([
            Item {
                font_size: 10.,
                line_height: 10.,
                padding_top: 0.,
            },
            Item {
                font_size: 32.,
                line_height: 32.,
                padding_top: 0.,
            },
            Item {
                font_size: 16.,
                line_height: 24.,
                padding_top: 7.,
            },
        ]);
        let selector = |index: usize| format!("item-{index}");
        let row = {
            let items = items.clone();
            frame(move |_| {
                div()
                    .flex()
                    .items_baseline()
                    .children(items.iter().enumerate().map(|(index, item)| {
                        let Item {
                            font_size,
                            line_height,
                            padding_top,
                        } = *item;
                        div()
                            .pt(px(padding_top))
                            .text_size(px(font_size))
                            .line_height(px(line_height))
                            .debug_selector(|| selector(index))
                            .child("Baseline")
                    }))
                    .into_any_element()
            })
        };
        let baselines = assert_frames_match_uncached_with(
            cx,
            vec![row],
            |_| {},
            |window| {
                let font_id = window
                    .text_system()
                    .resolve_font(&window.text_style().font());
                items
                    .iter()
                    .enumerate()
                    .map(|(index, item)| {
                        let Item {
                            font_size,
                            line_height,
                            padding_top,
                        } = *item;
                        let bounds = window.rendered_frame.debug_bounds[&selector(index)];
                        let offset = window.text_system().baseline_offset(
                            font_id,
                            px(font_size),
                            px(line_height),
                        );
                        bounds.top() + px(padding_top) + offset
                    })
                    .collect::<Vec<_>>()
            },
        );
        // Each item's baseline is snapped to a device pixel, so painted baselines may
        // differ by less than one.
        for baselines in &baselines[0] {
            for baseline in baselines {
                assert!(
                    (*baseline - baselines[0]).abs() < px(1.),
                    "baselines: {baselines:?}"
                );
            }
        }
    }

    #[test]
    fn border_widths_to_taffy_use_stroke_snapping() {
        let border_widths = Edges {
            top: Pixels(0.0).into(),
            right: Pixels(0.4).into(),
            bottom: Pixels(0.5).into(),
            left: Pixels(1.6).into(),
        };
        let taffy_border = border_widths_to_taffy(&border_widths, Pixels(16.0), 1.0);

        assert_eq!(
            taffy_border.top,
            taffy::style::LengthPercentage::length(0.0)
        );
        assert_eq!(
            taffy_border.right,
            taffy::style::LengthPercentage::length(1.0)
        );
        assert_eq!(
            taffy_border.bottom,
            taffy::style::LengthPercentage::length(1.0)
        );
        assert_eq!(
            taffy_border.left,
            taffy::style::LengthPercentage::length(2.0)
        );
    }

    #[crate::test]
    fn taffy_layout_engine_shrinks_after_sustained_low_usage(cx: &mut TestAppContext) {
        let count = Rc::new(Cell::new(2_000usize));
        let count_for_view = count.clone();
        let window = cx.open_window(size(px(800.), px(600.)), move |_, _| {
            struct DynamicList(Rc<Cell<usize>>);
            impl Render for DynamicList {
                fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                    let count = self.0.get();
                    div()
                        .flex()
                        .flex_col()
                        .children((0..count).map(|index| {
                            div()
                                .id(index)
                                .w(px(10.5))
                                .h(px(4.0))
                                .debug_selector(move || format!("item-{index}"))
                        }))
                        .child(MeasuredLeaf::new(size(px(20.), px(10.))))
                }
            }
            DynamicList(count_for_view)
        });
        let draw_and_stats = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
                let first_bounds = window.rendered_frame.debug_bounds.get("item-0").copied();
                (
                    window.layout_node_count(),
                    window.layout_node_capacity(),
                    window.layout_aux_allocated_bytes(),
                    first_bounds,
                )
            })
            .expect("window should remain open")
        };

        // Spike frame grows both Taffy node storage and auxiliary maps/vecs.
        let (spike_nodes, peak_node_capacity, peak_aux_bytes, _) = draw_and_stats(cx);
        assert!(spike_nodes >= 2_000);
        assert!(peak_node_capacity >= 2_000);
        assert!(peak_aux_bytes > MAX_IDLE_LAYOUT_BUFFER_BYTES * 4);

        // Drop to 4 items. First frame moves removed nodes to free_nodes; second frame
        // removes them from Taffy (frame 1 of low usage).
        count.set(4);
        let (_, _, _, expected_first_bounds) = draw_and_stats(cx);
        assert!(expected_first_bounds.is_some());
        for _ in 0..30 {
            draw_and_stats(cx);
        }
        let (_, mid_capacity, _, _) = draw_and_stats(cx);
        assert_eq!(mid_capacity, peak_node_capacity);

        // A recovery frame above peak_node_capacity / 4 resets the low-usage streak.
        count.set(peak_node_capacity / 2);
        draw_and_stats(cx);
        let (_, after_recovery_capacity, _, _) = draw_and_stats(cx);
        assert_eq!(after_recovery_capacity, peak_node_capacity);

        // Drop back to 4 items: 1 frame to queue free_nodes, then SHRINK_FRAMES - 1
        // low-usage frames must keep capacity intact.
        count.set(4);
        draw_and_stats(cx);
        for _ in 0..(LAYOUT_BUFFER_SHRINK_FRAMES - 1) {
            draw_and_stats(cx);
        }
        let (_, before_shrink_capacity, _, _) = {
            cx.update_window(window.into(), |_, window, _| {
                (
                    window.layout_node_count(),
                    window.layout_node_capacity(),
                    window.layout_aux_allocated_bytes(),
                    (),
                )
            })
            .expect("window should remain open")
        };
        assert_eq!(before_shrink_capacity, peak_node_capacity);

        // One more low-usage frame crosses the threshold and compacts node storage
        // and auxiliary buffers.
        let (_, shrunk_capacity, shrunk_aux_bytes, _) = draw_and_stats(cx);
        assert!(
            shrunk_capacity <= MIN_TAFFY_NODE_CAPACITY,
            "expected node capacity <= {MIN_TAFFY_NODE_CAPACITY}, got {shrunk_capacity}"
        );
        assert!(
            shrunk_aux_bytes < peak_aux_bytes / 4,
            "expected aux bytes < {}, got {shrunk_aux_bytes}",
            peak_aux_bytes / 4
        );

        // Subsequent frames preserve exact pixel-snapped layout bounds.
        let (post_nodes, post_capacity, _, post_first_bounds) = draw_and_stats(cx);
        assert!(post_nodes > 0 && post_nodes < 20);
        assert!(post_capacity <= MIN_TAFFY_NODE_CAPACITY);
        assert_eq!(post_first_bounds, expected_first_bounds);
    }

    #[crate::test]
    fn taffy_compaction_preserves_cached_views_and_clear_layout_cache_releases_capacity(
        cx: &mut TestAppContext,
    ) {
        let show_heavy = Rc::new(Cell::new(true));
        let tick = Rc::new(Cell::new(0usize));
        let panel_renders = Rc::new(Cell::new(0usize));
        let panel_handle = Rc::new(std::cell::RefCell::new(None));

        struct CachedPanel(Rc<Cell<usize>>);
        impl Render for CachedPanel {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.0.set(self.0.get() + 1);
                div()
                    .flex()
                    .w(px(120.))
                    .h(px(40.))
                    .debug_selector(|| "cached-panel".to_string())
                    .children((0..6).map(|i| div().id(i).size(px(10.))))
            }
        }

        struct RootView {
            show_heavy: Rc<Cell<bool>>,
            tick: Rc<Cell<usize>>,
            panel: crate::Entity<CachedPanel>,
        }
        impl Render for RootView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let mut root = div()
                    .size_full()
                    .bg(if self.tick.get().is_multiple_of(2) {
                        crate::white()
                    } else {
                        crate::black()
                    })
                    .child(
                        self.panel
                            .clone()
                            .cached(crate::StyleRefinement::default().size(px(120.))),
                    );
                if self.show_heavy.get() {
                    root = root.children((0..1_500).map(|i| div().id(i + 100).size(px(5.))));
                }
                root
            }
        }

        let show_heavy_view = show_heavy.clone();
        let tick_view = tick.clone();
        let panel_renders_view = panel_renders.clone();
        let panel_handle_view = panel_handle.clone();
        let window = cx.open_window(size(px(800.), px(600.)), move |_, cx| {
            let panel = cx.new(|_| CachedPanel(panel_renders_view));
            *panel_handle_view.borrow_mut() = Some(panel.clone());
            RootView {
                show_heavy: show_heavy_view,
                tick: tick_view,
                panel,
            }
        });
        let root = window.root(cx).expect("window should have a root");
        let panel = panel_handle.borrow().clone().unwrap();

        cx.run_until_parked();
        let (peak_capacity, expected_panel_bounds) = cx
            .update_window(window.into(), |_, window, _| {
                (
                    window.layout_node_capacity(),
                    window.rendered_frame.debug_bounds["cached-panel"],
                )
            })
            .expect("window should remain open");
        assert!(peak_capacity >= 1_500);
        assert_eq!(panel_renders.get(), 1);

        // Hide the heavy subtree and advance frames using cached-view replay
        // (`clear_dropping`) without dirtying `panel`.
        show_heavy.set(false);
        for next in 1..=(LAYOUT_BUFFER_SHRINK_FRAMES as usize + 3) {
            tick.set(next);
            root.update(cx, |_, cx| cx.notify());
            cx.run_until_parked();
        }
        assert_eq!(panel_renders.get(), 1);
        let shrunk_capacity = cx
            .update_window(window.into(), |_, window, _| window.layout_node_capacity())
            .expect("window should remain open");
        assert!(
            shrunk_capacity <= MIN_TAFFY_NODE_CAPACITY,
            "expected compacted capacity <= {MIN_TAFFY_NODE_CAPACITY}, got {shrunk_capacity}"
        );

        // Dirtying the cached view after compaction rebuilds its layout cleanly.
        panel.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        assert_eq!(panel_renders.get(), 2);
        let panel_bounds_after = cx
            .update_window(window.into(), |_, window, _| {
                window.rendered_frame.debug_bounds["cached-panel"]
            })
            .expect("window should remain open");
        assert_eq!(panel_bounds_after, expected_panel_bounds);

        // Explicit `clear_layout_cache()` releases capacity immediately too.
        show_heavy.set(true);
        tick.set(tick.get() + 1);
        root.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, _| {
            assert!(window.layout_node_capacity() >= 1_500);
            window.clear_layout_cache();
            assert_eq!(window.layout_node_capacity(), 0);
            assert_eq!(window.layout_aux_allocated_bytes(), 0);
        })
        .expect("window should remain open");
    }

    #[crate::test]
    fn taffy_shrinks_with_headroom_for_peak_low_usage(cx: &mut TestAppContext) {
        let count = Rc::new(Cell::new(2_000usize));
        let count_for_view = count.clone();
        let window = cx.open_window(size(px(800.), px(600.)), move |_, _| {
            struct DynamicList(Rc<Cell<usize>>);
            impl Render for DynamicList {
                fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                    let count = self.0.get();
                    div()
                        .flex()
                        .children((0..count).map(|index| div().id(index).size(px(4.))))
                }
            }
            DynamicList(count_for_view)
        });
        let draw_capacity = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
                window.layout_node_capacity()
            })
            .expect("window should remain open")
        };

        let peak = draw_capacity(cx);
        assert!(peak >= 2_000);

        // Evict spike nodes (1 frame queues free_nodes, next frame removes them).
        count.set(4);
        draw_capacity(cx);

        // Within the 64-frame low-usage window, include a 200-node frame (still <= peak / 4).
        for frame in 0..LAYOUT_BUFFER_SHRINK_FRAMES {
            count.set(if frame == 10 { 200 } else { 4 });
            draw_capacity(cx);
        }
        let stepped = cx
            .update_window(window.into(), |_, window, _| window.layout_node_capacity())
            .expect("window should remain open");
        assert!(
            (400..=512).contains(&stepped),
            "expected ~2x headroom for 200 peak low nodes, got {stepped}"
        );

        // Another 64 frames at 4 nodes shrink all the way down to MIN_TAFFY_NODE_CAPACITY.
        count.set(4);
        for _ in 0..LAYOUT_BUFFER_SHRINK_FRAMES {
            draw_capacity(cx);
        }
        let final_capacity = cx
            .update_window(window.into(), |_, window, _| window.layout_node_capacity())
            .expect("window should remain open");
        assert!(
            final_capacity <= MIN_TAFFY_NODE_CAPACITY,
            "expected final capacity <= {MIN_TAFFY_NODE_CAPACITY}, got {final_capacity}"
        );
    }

    #[crate::test]
    fn cached_node_size_stays_compact() {
        assert!(size_of::<CachedNode>() <= 16);
    }

    #[crate::test]
    fn reused_node_with_explicit_size_remeasures_when_is_replaced_changes(cx: &mut TestAppContext) {
        let is_replaced = Rc::new(Cell::new(false));
        let measures = Rc::new(Cell::new(0usize));
        let observed_available = Rc::new(RefCell::new(Vec::<Size<AvailableSpace>>::new()));

        struct ReplacedMeasureLeaf {
            is_replaced: Rc<Cell<bool>>,
            measures: Rc<Cell<usize>>,
            observed_available: Rc<RefCell<Vec<Size<AvailableSpace>>>>,
        }

        impl Element for ReplacedMeasureLeaf {
            type RequestLayoutState = ();
            type PrepaintState = ();

            fn id(&self) -> Option<ElementId> {
                None
            }

            fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
                None
            }

            fn request_layout(
                &mut self,
                _: Option<&GlobalElementId>,
                _: Option<&InspectorElementId>,
                window: &mut Window,
                _: &mut App,
            ) -> (LayoutId, ()) {
                let mut style = Style::default();
                style.size = size(px(100.).into(), px(50.).into());
                style.padding = Edges::all(px(10.).into());
                let measures = self.measures.clone();
                let observed_available = self.observed_available.clone();
                let layout_id = window.request_keyed_measure(
                    LayoutRequest {
                        style: &style,
                        is_replaced: self.is_replaced.get(),
                    },
                    (),
                    |_, _| true,
                    move |_, _, available_space, _, _, _| {
                        measures.set(measures.get() + 1);
                        observed_available.borrow_mut().push(available_space);
                        LeafMeasurement {
                            size: size(px(10.), px(10.)),
                            first_baseline: None,
                        }
                    },
                );
                (layout_id, ())
            }

            fn prepaint(
                &mut self,
                _: Option<&GlobalElementId>,
                _: Option<&InspectorElementId>,
                _: Bounds<Pixels>,
                _: &mut (),
                _: &mut Window,
                _: &mut App,
            ) {
            }

            fn paint(
                &mut self,
                _: Option<&GlobalElementId>,
                _: Option<&InspectorElementId>,
                _: Bounds<Pixels>,
                _: &mut (),
                _: &mut (),
                _: &mut Window,
                _: &mut App,
            ) {
            }
        }

        let is_replaced_for_view = is_replaced.clone();
        let measures_for_view = measures.clone();
        let observed_for_view = observed_available.clone();
        let window = cx.open_window(size(px(800.), px(600.)), move |_, _| {
            struct Host {
                is_replaced: Rc<Cell<bool>>,
                measures: Rc<Cell<usize>>,
                observed_available: Rc<RefCell<Vec<Size<AvailableSpace>>>>,
            }
            impl Render for Host {
                fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                    div()
                        .flex()
                        .flex_col()
                        .w(px(200.))
                        .h(px(200.))
                        .child(ReplacedMeasureLeaf {
                            is_replaced: self.is_replaced.clone(),
                            measures: self.measures.clone(),
                            observed_available: self.observed_available.clone(),
                        })
                }
            }
            Host {
                is_replaced: is_replaced_for_view,
                measures: measures_for_view,
                observed_available: observed_for_view,
            }
        });

        let draw = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            })
            .expect("window should remain open");
        };

        draw(cx);
        let first_measures = measures.get();
        let first_available = observed_available.borrow().last().copied();
        assert!(first_measures >= 1);

        is_replaced.set(true);
        draw(cx);
        let second_measures = measures.get();
        let second_available = observed_available.borrow().last().copied();
        assert!(
            second_measures > first_measures,
            "expected remeasure when is_replaced toggled: {first_measures} -> {second_measures}"
        );
        assert_ne!(
            first_available, second_available,
            "expected replaced_element_space to change available space"
        );

        draw(cx);
        assert_eq!(measures.get(), second_measures);
    }

    #[crate::test]
    fn grid_template_matches_and_updates_cached_layout(cx: &mut TestAppContext) {
        let grid_cols = Rc::new(Cell::new(Some(GridTemplate {
            repeat: 2,
            min_size: crate::GridTemplateMinSize::Zero,
        })));
        let measures = Rc::new(Cell::new(0usize));

        let grid_cols_for_view = grid_cols.clone();
        let measures_for_view = measures.clone();
        let window = cx.open_window(size(px(200.), px(100.)), move |_, _| {
            struct GridHost {
                grid_cols: Rc<Cell<Option<GridTemplate>>>,
                measures: Rc<Cell<usize>>,
            }
            impl Render for GridHost {
                fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                    let mut root = div().w(px(200.)).h(px(100.));
                    root.style().display = Some(crate::Display::Grid);
                    root.style().grid_cols = self.grid_cols.get();
                    root.child(div().debug_selector(|| "cell".into()).child(
                        MeasuredLeaf::with_counter(size(px(10.), px(10.)), self.measures.clone()),
                    ))
                }
            }
            GridHost {
                grid_cols: grid_cols_for_view,
                measures: measures_for_view,
            }
        });

        let draw = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
                window.rendered_frame.debug_bounds["cell"].size.width
            })
            .expect("window should remain open")
        };

        assert_eq!(draw(cx), px(100.));
        let measures_after_first = measures.get();

        // Steady-state frame with identical grid template should hit Taffy's cache.
        assert_eq!(draw(cx), px(100.));
        assert_eq!(measures.get(), measures_after_first);

        grid_cols.set(Some(GridTemplate {
            repeat: 4,
            min_size: crate::GridTemplateMinSize::Zero,
        }));
        assert_eq!(draw(cx), px(50.));

        grid_cols.set(None);
        assert_eq!(draw(cx), px(200.));
    }
}
