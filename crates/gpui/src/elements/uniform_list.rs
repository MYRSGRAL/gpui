//! A scrollable list of elements with uniform height, optimized for large lists.
//! Rather than use the full taffy layout system, uniform_list simply measures
//! the first element and then lays out all remaining elements in a line based on that
//! measurement. This is much faster than the full layout system, but only works for
//! elements with uniform height.

use crate::elements::interactivity::UniformChildBounds;
use crate::{
    AnyElement, App, AvailableSpace, Bounds, ContentMask, Display, Element, ElementId, Entity,
    GlobalElementId, Hitbox, InspectorElementId, InteractiveElement, Interactivity, IntoElement,
    LayoutId, ListSizingBehavior, Overflow, Pixels, Point, ScrollHandle, Size, StyleRefinement,
    Styled, Window, element::ElementBox, geometry::PrecisePixels, point, size,
};
use smallvec::SmallVec;
use std::{cell::RefCell, cmp, ops::Range, rc::Rc};

use super::ListHorizontalSizingBehavior;

/// uniform_list provides lazy rendering for a set of items that are of uniform height.
/// When rendered into a container with overflow-y: hidden and a fixed (or max) height,
/// uniform_list will only render the visible subset of items.
#[track_caller]
pub fn uniform_list<R>(
    id: impl Into<ElementId>,
    item_count: usize,
    f: impl 'static + Fn(Range<usize>, &mut Window, &mut App) -> Vec<R>,
) -> UniformList
where
    R: IntoElement,
{
    let mut interactivity = Interactivity::boxed();
    interactivity.element_id = Some(id.into());
    interactivity.base_style.overflow.y = Some(Overflow::Scroll);

    let render_range = move |range: Range<usize>, window: &mut Window, cx: &mut App| {
        f(range, window, cx)
            .into_iter()
            .map(|component| component.into_any_element())
            .collect()
    };

    UniformList {
        item_count,
        item_to_measure_index: 0,
        render_items: Box::new(render_range),
        decorations: Vec::new(),
        interactivity,
        scroll_handle: None,
        y_flipped: None,
        sizing_behavior: ListSizingBehavior::default(),
        horizontal_sizing_behavior: ListHorizontalSizingBehavior::default(),
    }
}

type RenderItems =
    dyn for<'a> Fn(Range<usize>, &'a mut Window, &'a mut App) -> SmallVec<[AnyElement; 64]>;

/// A list element for efficiently laying out and displaying a list of uniform-height elements.
pub struct UniformList {
    item_count: usize,
    item_to_measure_index: usize,
    render_items: Box<RenderItems>,
    decorations: Vec<Box<dyn UniformListDecoration>>,
    interactivity: ElementBox<Interactivity>,
    scroll_handle: Option<UniformListScrollHandle>,
    y_flipped: Option<bool>,
    sizing_behavior: ListSizingBehavior,
    horizontal_sizing_behavior: ListHorizontalSizingBehavior,
}

/// Frame state used by the [UniformList].
pub struct UniformListFrameState {
    measured_item: Option<ElementBox<MeasuredItem>>,
    items: SmallVec<[AnyElement; 32]>,
    decorations: SmallVec<[AnyElement; 2]>,
}

struct MeasuredItem {
    size: Size<Pixels>,
    text_style: crate::TextStyle,
    rem_size: Pixels,
    focus: Option<crate::FocusId>,
}

struct UntrackedListScrollState {
    y_flipped: bool,
    max_scroll_offset: PrecisePixels,
}

/// A handle for controlling the scroll position of a uniform list.
/// This should be stored in your view and passed to the uniform_list on each frame.
#[derive(Clone, Debug, Default)]
pub struct UniformListScrollHandle(pub Rc<RefCell<UniformListScrollState>>);

const SCROLL_TO_BOTTOM: usize = usize::MAX;

/// Where to place the element scrolled to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollStrategy {
    /// Place the element at the top of the list's viewport.
    Top,
    /// Attempt to place the element in the middle of the list's viewport.
    /// May not be possible if there's not enough list items above the item scrolled to:
    /// in this case, the element will be placed at the closest possible position.
    Center,
    /// Attempt to place the element at the bottom of the list's viewport.
    /// May not be possible if there's not enough list items above the item scrolled to:
    /// in this case, the element will be placed at the closest possible position.
    Bottom,
    /// Scroll just enough to show the whole item. If the item is taller than
    /// the viewport, scroll just enough for the item to fill the viewport.
    Nearest,
}

#[derive(Clone, Copy, Debug)]
#[allow(missing_docs)]
pub struct DeferredScrollToItem {
    /// The item index to scroll to
    pub item_index: usize,
    /// The scroll strategy to use
    pub strategy: ScrollStrategy,
    /// The offset in number of items
    pub offset: usize,
    pub scroll_strict: bool,
}

#[derive(Clone, Debug, Default)]
#[allow(missing_docs)]
pub struct UniformListScrollState {
    pub base_handle: ScrollHandle,
    pub deferred_scroll_to_item: Option<DeferredScrollToItem>,
    /// Size of the item, captured during last layout.
    pub last_item_size: Option<ItemSize>,
    /// Whether the list was vertically flipped during last layout.
    pub y_flipped: bool,
}

#[derive(Copy, Clone, Debug, Default)]
/// The size of the item and its contents.
pub struct ItemSize {
    /// The size of the item.
    pub item: Size<Pixels>,
    /// The size of the item's contents, which may be larger than the item itself,
    /// if the item was bounded by a parent element.
    pub contents: Size<Pixels>,
}

impl UniformListScrollHandle {
    /// Create a new scroll handle to bind to a uniform list.
    pub fn new() -> Self {
        Self(Rc::new(RefCell::new(UniformListScrollState {
            base_handle: ScrollHandle::new(),
            deferred_scroll_to_item: None,
            last_item_size: None,
            y_flipped: false,
        })))
    }

    /// Scroll the list so that the given item index is visible.
    ///
    /// This uses non-strict scrolling: if the item is already fully visible, no scrolling occurs.
    /// If the item is out of view, it scrolls the minimum amount to bring it into view according
    /// to the strategy.
    pub fn scroll_to_item(&self, ix: usize, strategy: ScrollStrategy) {
        self.0.borrow_mut().deferred_scroll_to_item = Some(DeferredScrollToItem {
            item_index: ix,
            strategy,
            offset: 0,
            scroll_strict: false,
        });
    }

    /// Scroll the list so that the given item index is at scroll strategy position.
    ///
    /// This uses strict scrolling: the item will always be scrolled to match the strategy position,
    /// even if it's already visible. Use this when you need precise positioning.
    pub fn scroll_to_item_strict(&self, ix: usize, strategy: ScrollStrategy) {
        self.0.borrow_mut().deferred_scroll_to_item = Some(DeferredScrollToItem {
            item_index: ix,
            strategy,
            offset: 0,
            scroll_strict: true,
        });
    }

    /// Scroll the list to the given item index with an offset in number of items.
    ///
    /// This uses non-strict scrolling: if the item is already visible within the offset region,
    /// no scrolling occurs.
    ///
    /// The offset parameter shrinks the effective viewport by the specified number of items
    /// from the corresponding edge, then applies the scroll strategy within that reduced viewport:
    /// - `ScrollStrategy::Top`: Shrinks from top, positions item at the new top
    /// - `ScrollStrategy::Center`: Shrinks from top, centers item in the reduced viewport
    /// - `ScrollStrategy::Bottom`: Shrinks from bottom, positions item at the new bottom
    pub fn scroll_to_item_with_offset(&self, ix: usize, strategy: ScrollStrategy, offset: usize) {
        self.0.borrow_mut().deferred_scroll_to_item = Some(DeferredScrollToItem {
            item_index: ix,
            strategy,
            offset,
            scroll_strict: false,
        });
    }

    /// Scroll the list so that the given item index is at the exact scroll strategy position with an offset.
    ///
    /// This uses strict scrolling: the item will always be scrolled to match the strategy position,
    /// even if it's already visible.
    ///
    /// The offset parameter shrinks the effective viewport by the specified number of items
    /// from the corresponding edge, then applies the scroll strategy within that reduced viewport:
    /// - `ScrollStrategy::Top`: Shrinks from top, positions item at the new top
    /// - `ScrollStrategy::Center`: Shrinks from top, centers item in the reduced viewport
    /// - `ScrollStrategy::Bottom`: Shrinks from bottom, positions item at the new bottom
    pub fn scroll_to_item_strict_with_offset(
        &self,
        ix: usize,
        strategy: ScrollStrategy,
        offset: usize,
    ) {
        self.0.borrow_mut().deferred_scroll_to_item = Some(DeferredScrollToItem {
            item_index: ix,
            strategy,
            offset,
            scroll_strict: true,
        });
    }

    /// Check if the list is flipped vertically.
    pub fn y_flipped(&self) -> bool {
        self.0.borrow().y_flipped
    }

    /// Get the pending scroll target, or the topmost visible item's index
    /// when no scroll is pending. Returns zero for an empty list.
    #[cfg(any(test, feature = "test-support"))]
    pub fn logical_scroll_top_index(&self) -> usize {
        let this = self.0.borrow();
        this.deferred_scroll_to_item
            .as_ref()
            .map(|deferred| deferred.item_index)
            .unwrap_or_else(|| this.base_handle.logical_scroll_top().0)
    }

    /// Checks if the list can be scrolled vertically.
    pub fn is_scrollable(&self) -> bool {
        self.is_scrolled_to_end().is_some()
    }

    /// Whether the list is scrolled to the end, or `None` if the list is
    /// not scrollable.
    pub fn is_scrolled_to_end(&self) -> Option<bool> {
        self.0.borrow().base_handle.is_scrolled_to_end()
    }

    /// Scroll to the bottom of the list.
    pub fn scroll_to_bottom(&self) {
        self.scroll_to_item(SCROLL_TO_BOTTOM, ScrollStrategy::Bottom);
    }
}

impl Styled for UniformList {
    fn style(&mut self) -> &mut StyleRefinement {
        self.interactivity.discard_resolved_style();
        &mut self.interactivity.base_style
    }
}

impl Element for UniformList {
    type RequestLayoutState = UniformListFrameState;
    type PrepaintState = Option<Hitbox>;

    fn id(&self) -> Option<ElementId> {
        self.interactivity.element_id.clone()
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn a11y_role(&self) -> Option<accesskit::Role> {
        self.interactivity.a11y_role()
    }

    fn write_a11y_info(&self, node: &mut accesskit::Node) {
        self.interactivity.write_a11y_info(node);
    }

    fn a11y_synthetic_children(
        &mut self,
        _prepaint: &mut Self::PrepaintState,
        builder: &mut crate::A11ySubtreeBuilder,
    ) {
        if let Some(f) = self.interactivity.a11y_synthetic_children.take() {
            f(builder);
        }
    }

    fn request_layout(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let max_items = self.item_count;
        let mut measured_item = None;
        let layout_id = self.interactivity.request_layout_keeping_style(
            global_id,
            inspector_id,
            window,
            cx,
            |style, window, cx| {
                window.with_text_style(style.text_style().cloned(), |window| {
                    if self.sizing_behavior != ListSizingBehavior::Infer {
                        return window.request_layout_with_style(style, None, cx);
                    }

                    let text_style = window.text_style();
                    let rem_size = window.rem_size();
                    let focus = window.focused(cx).map(|handle| handle.id);
                    let dragging = cx.has_active_drag();
                    let item_size = Self::measure_item(
                        &*self.render_items,
                        max_items,
                        self.item_to_measure_index,
                        window,
                        cx,
                    );
                    if !dragging {
                        measured_item = Some(ElementBox::new_with(|| MeasuredItem {
                            size: item_size,
                            text_style,
                            rem_size,
                            focus,
                        }));
                    }
                    window.request_keyed_measure(
                        style,
                        (item_size, max_items),
                        |key, previous| key == previous,
                        |&(item_size, max_items), known_dimensions, available_space, _, _, _| {
                            let desired_height =
                                Pixels::from(PrecisePixels::from(item_size.height) * max_items);
                            let width =
                                known_dimensions
                                    .width
                                    .unwrap_or(match available_space.width {
                                        AvailableSpace::Definite(x) => x,
                                        AvailableSpace::MinContent | AvailableSpace::MaxContent => {
                                            item_size.width
                                        }
                                    });
                            let height = match available_space.height {
                                AvailableSpace::Definite(height) => desired_height.min(height),
                                AvailableSpace::MinContent | AvailableSpace::MaxContent => {
                                    desired_height
                                }
                            };
                            crate::taffy::LeafMeasurement {
                                size: size(width, height),
                                first_baseline: None,
                            }
                        },
                    )
                })
            },
        );

        (
            layout_id,
            UniformListFrameState {
                measured_item,
                items: SmallVec::new(),
                decorations: SmallVec::new(),
            },
        )
    }

    fn prepaint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        frame_state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Hitbox> {
        let border = window.element_border();
        let padding = window.element_padding();

        let padded_bounds = Bounds::from_corners(
            bounds.origin + point(border.left + padding.left, border.top + padding.top),
            bounds.bottom_right()
                - point(border.right + padding.right, border.bottom + padding.bottom),
        );

        let can_scroll_horizontally = matches!(
            self.horizontal_sizing_behavior,
            ListHorizontalSizingBehavior::Unconstrained
        );

        let longest_item_size = self.prepaint_item_size(global_id, frame_state, window, cx);
        let content_width = if can_scroll_horizontally {
            padded_bounds.size.width.max(longest_item_size.width)
        } else {
            padded_bounds.size.width
        };
        let item_height = PrecisePixels::from(longest_item_size.height);
        let content_height = item_height * self.item_count;
        let list_height = PrecisePixels::from(padded_bounds.size.height);
        // The list's own height is rounded to the precision of `Pixels`, so rows that fit can
        // seem to overflow it by a tiny fraction of a pixel.
        let overflow = content_height - list_height;
        let max_scroll_offset = if overflow.round_to_hundredth() > PrecisePixels::ZERO {
            overflow
        } else {
            PrecisePixels::ZERO
        };
        let content_size = Size {
            width: content_width,
            height: Pixels::from(content_height),
        };

        let unscrolled = RefCell::default();
        let shared_scroll_offset = self.interactivity.scroll_offset.clone();
        let shared_scroll_offset = shared_scroll_offset.as_deref().unwrap_or(&unscrolled);
        let y_flipped = if let Some(handle) = self.scroll_handle.as_ref() {
            handle.y_flipped()
        } else {
            let y_flipped = self.y_flipped.unwrap_or_default();
            if self.interactivity.scroll_offset.is_none() {
                if y_flipped {
                    unscrolled.borrow_mut().y = -max_scroll_offset;
                }
            } else if let Some(global_id) = global_id {
                window.with_element_state(
                    global_id,
                    |previous: Option<UntrackedListScrollState>, _| {
                        match previous {
                            Some(previous) if previous.y_flipped != y_flipped => {
                                let mut offset = shared_scroll_offset.borrow_mut();
                                offset.y = -previous.max_scroll_offset - offset.y;
                            }
                            None if y_flipped => {
                                shared_scroll_offset.borrow_mut().y = -max_scroll_offset;
                            }
                            _ => {}
                        }
                        (
                            (),
                            UntrackedListScrollState {
                                y_flipped,
                                max_scroll_offset,
                            },
                        )
                    },
                );
            }
            y_flipped
        };
        let children = UniformChildBounds::new(
            Bounds::new(
                padded_bounds.origin,
                size(content_width, longest_item_size.height),
            ),
            self.item_count,
            padding.top,
            padded_bounds.size.height + padding.bottom,
            y_flipped,
        );
        let shared_scroll_to_item = self.scroll_handle.as_mut().and_then(|handle| {
            let mut handle = handle.0.borrow_mut();
            handle.base_handle.set_uniform_children(children);
            handle.last_item_size = Some(ItemSize {
                item: padded_bounds.size,
                contents: content_size,
            });
            // A list may know its row count before the rows have a measurable height.
            if content_height > PrecisePixels::ZERO && list_height > PrecisePixels::ZERO {
                handle.deferred_scroll_to_item.take()
            } else {
                None
            }
        });

        self.interactivity.uniform_scroll_max_y = Some(max_scroll_offset);
        self.interactivity.prepaint(
            global_id,
            inspector_id,
            bounds,
            content_size,
            window,
            cx,
            |style, _, hitbox, window, cx| {
                // skip rows and decorations
                if style.display == Display::None {
                    return hitbox;
                }

                if self.item_count > 0 {
                    let mut scroll_offset = shared_scroll_offset.borrow_mut();
                    let content_width = content_size.width + padding.left + padding.right;
                    let is_scrolled_horizontally =
                        can_scroll_horizontally && scroll_offset.x != PrecisePixels::ZERO;
                    if is_scrolled_horizontally && content_width <= padded_bounds.size.width {
                        scroll_offset.x = PrecisePixels::ZERO;
                    }

                    if shared_scroll_to_item
                        .is_some_and(|request| request.item_index == SCROLL_TO_BOTTOM)
                    {
                        scroll_offset.y = -max_scroll_offset;
                    } else if let Some(DeferredScrollToItem {
                        mut item_index,
                        strategy,
                        offset,
                        scroll_strict,
                    }) = shared_scroll_to_item
                    {
                        if y_flipped {
                            item_index = (self.item_count - 1).saturating_sub(item_index);
                        }
                        let item_top = item_height * item_index;
                        let item_bottom = item_top + item_height;
                        let scroll_top = -scroll_offset.y;
                        // A resize can leave fewer rows than the requested gap.
                        let offset_pixels = (item_height * offset).clamp(
                            PrecisePixels::ZERO,
                            (list_height - item_height).max(PrecisePixels::ZERO),
                        );

                        let (top, bottom) = match strategy {
                            ScrollStrategy::Bottom => {
                                (PrecisePixels::ZERO, list_height - offset_pixels)
                            }
                            ScrollStrategy::Top
                            | ScrollStrategy::Center
                            | ScrollStrategy::Nearest => (offset_pixels, list_height),
                        };
                        // Строки видны и в отступах, пока не выйдут за внутренний край рамки.
                        let (visible_top, visible_bottom) = if scroll_strict || offset != 0 {
                            (top, bottom)
                        } else {
                            (
                                -PrecisePixels::from(padding.top),
                                list_height + PrecisePixels::from(padding.bottom),
                            )
                        };
                        let is_above = item_top < scroll_top + visible_top;
                        let is_below = item_bottom > scroll_top + visible_bottom;

                        if scroll_strict || is_above || is_below {
                            let target = match strategy {
                                ScrollStrategy::Top => item_top - top,
                                ScrollStrategy::Center => {
                                    let item_center = item_top + item_height / 2.0;
                                    let viewport_center = top + (bottom - top) / 2.0;
                                    item_center - viewport_center
                                }
                                ScrollStrategy::Bottom => item_bottom - bottom,
                                ScrollStrategy::Nearest => {
                                    let top_aligned = item_top - visible_top;
                                    let bottom_aligned = item_bottom - visible_bottom;
                                    if top_aligned > bottom_aligned {
                                        scroll_top.clamp(bottom_aligned, top_aligned)
                                    } else {
                                        scroll_top.clamp(top_aligned, bottom_aligned)
                                    }
                                }
                            };
                            scroll_offset.y = -target.clamp(PrecisePixels::ZERO, max_scroll_offset);
                        }
                    }

                    // Rows are whole device pixels tall, so snapping the scroll position
                    // rather than each row's keeps them from rounding apart.
                    let scroll_top = -scroll_offset.y.map(|y| window.pixel_snap_f64(y));
                    let visible_range = children.visible_rows(scroll_offset.y);
                    let mut offset = scroll_offset.map(Pixels::from);
                    offset.y = Pixels::from(-scroll_top);
                    drop(scroll_offset);

                    let items = if y_flipped {
                        let flipped_range = self.item_count.saturating_sub(visible_range.end)
                            ..self.item_count.saturating_sub(visible_range.start);
                        let mut items = (self.render_items)(flipped_range, window, cx);
                        items.reverse();
                        items
                    } else {
                        (self.render_items)(visible_range.clone(), window, cx)
                    };

                    let content_mask = ContentMask { bounds };
                    window.with_content_mask(Some(content_mask), |window| {
                        for (mut item, ix) in items.into_iter().zip(visible_range.clone()) {
                            let item_top = item_height * ix - scroll_top;
                            let item_origin =
                                padded_bounds.origin + point(offset.x, Pixels::from(item_top));

                            let available_space = size(
                                AvailableSpace::Definite(content_size.width),
                                AvailableSpace::Definite(longest_item_size.height),
                            );
                            item.layout_as_root(available_space, window, cx);
                            item.prepaint_at(item_origin, window, cx);
                            frame_state.items.push(item);
                        }

                        let bounds = Bounds::new(padded_bounds.origin + offset, padded_bounds.size);
                        for decoration in &self.decorations {
                            let mut decoration = decoration.as_ref().compute(
                                visible_range.clone(),
                                bounds,
                                offset,
                                longest_item_size.height,
                                self.item_count,
                                window,
                                cx,
                            );
                            let available_space = size(
                                AvailableSpace::Definite(bounds.size.width),
                                AvailableSpace::Definite(bounds.size.height),
                            );
                            decoration.layout_as_root(available_space, window, cx);
                            decoration.prepaint_at(bounds.origin, window, cx);
                            frame_state.decorations.push(decoration);
                        }
                    });
                }

                hitbox
            },
        )
    }

    fn paint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<crate::Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        hitbox: &mut Option<Hitbox>,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.interactivity.paint(
            global_id,
            inspector_id,
            bounds,
            hitbox.as_ref(),
            window,
            cx,
            |_, window, cx| {
                for item in &mut request_layout.items {
                    item.paint(window, cx);
                }
                for decoration in &mut request_layout.decorations {
                    decoration.paint(window, cx);
                }
            },
        )
    }
}

/// A decoration for a [`UniformList`]. This can be used for various things,
/// such as rendering indent guides, or other visual effects.
pub trait UniformListDecoration {
    /// Compute the decoration element, given the visible range of list items,
    /// the bounds of the list, and the height of each item.
    fn compute(
        &self,
        visible_range: Range<usize>,
        bounds: Bounds<Pixels>,
        scroll_offset: Point<Pixels>,
        item_height: Pixels,
        item_count: usize,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement;
}

impl<T: UniformListDecoration + 'static> UniformListDecoration for Entity<T> {
    fn compute(
        &self,
        visible_range: Range<usize>,
        bounds: Bounds<Pixels>,
        scroll_offset: Point<Pixels>,
        item_height: Pixels,
        item_count: usize,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        self.update(cx, |inner, cx| {
            inner.compute(
                visible_range,
                bounds,
                scroll_offset,
                item_height,
                item_count,
                window,
                cx,
            )
        })
    }
}

impl UniformList {
    /// Selects a specific list item for measurement.
    pub fn with_width_from_item(mut self, item_index: Option<usize>) -> Self {
        self.item_to_measure_index = item_index.unwrap_or(0);
        self
    }

    /// Sets the sizing behavior, similar to the `List` element.
    pub fn with_sizing_behavior(mut self, behavior: ListSizingBehavior) -> Self {
        self.sizing_behavior = behavior;
        self
    }

    /// Sets the horizontal sizing behavior, controlling the way list items laid out horizontally.
    /// With [`ListHorizontalSizingBehavior::Unconstrained`] behavior, every item and the list itself will
    /// have the size of the widest item and lay out pushing the `end_slot` to the right end.
    pub fn with_horizontal_sizing_behavior(
        mut self,
        behavior: ListHorizontalSizingBehavior,
    ) -> Self {
        self.horizontal_sizing_behavior = behavior;
        match behavior {
            ListHorizontalSizingBehavior::FitList => {
                self.style().overflow.x = None;
            }
            ListHorizontalSizingBehavior::Unconstrained => {
                self.style().overflow.x = Some(Overflow::Scroll);
            }
        }
        self
    }

    /// Adds a decoration element to the list.
    pub fn with_decoration(mut self, decoration: impl UniformListDecoration + 'static) -> Self {
        self.decorations.push(Box::new(decoration));
        self
    }

    fn prepaint_item_size(
        &self,
        global_id: Option<&GlobalElementId>,
        frame_state: &UniformListFrameState,
        window: &mut Window,
        cx: &mut App,
    ) -> Size<Pixels> {
        if self.item_count == 0 {
            return Size::default();
        }

        let interaction = &self.interactivity;
        let text_style = if interaction.focus_style.is_none()
            && interaction.in_focus_style.is_none()
            && interaction.focus_visible_style.is_none()
            && interaction.hover_style.is_none()
            && interaction.group_hover_style.is_none()
            && interaction.active_style.is_none()
            && interaction.group_active_style.is_none()
        {
            let text = &interaction.base_style.text;
            text.is_some().then(|| text.clone())
        } else {
            interaction
                .compute_style(global_id, None, window, cx)
                .text_style()
                .cloned()
        };
        window.with_text_style(text_style, |window| {
            if let Some(item) = &frame_state.measured_item
                && !cx.has_active_drag()
                && item.rem_size == window.rem_size()
                && item.focus == window.focused(cx).map(|handle| handle.id)
                && item.text_style == window.text_style()
            {
                return item.size;
            }
            Self::measure_item(
                &*self.render_items,
                self.item_count,
                self.item_to_measure_index,
                window,
                cx,
            )
        })
    }

    fn measure_item(
        render_items: &RenderItems,
        item_count: usize,
        item_to_measure_index: usize,
        window: &mut Window,
        cx: &mut App,
    ) -> Size<Pixels> {
        if item_count == 0 {
            return Size::default();
        }
        let item_ix = cmp::min(item_to_measure_index, item_count - 1);
        let mut items = render_items(item_ix..item_ix + 1, window, cx);
        let Some(mut item_to_measure) = items.pop() else {
            return Size::default();
        };
        item_to_measure.layout_as_root(
            size(AvailableSpace::MaxContent, AvailableSpace::MinContent),
            window,
            cx,
        )
    }

    /// Track and render scroll state of this list with reference to the given scroll handle.
    pub fn track_scroll(mut self, handle: &UniformListScrollHandle) -> Self {
        self.interactivity.tracked_scroll_handle = Some(handle.0.borrow().base_handle.clone());
        self.scroll_handle = Some(handle.clone());
        self.apply_y_flipped();
        self
    }

    /// Sets whether the list is flipped vertically, such that item 0 appears at the bottom.
    pub fn y_flipped(mut self, y_flipped: bool) -> Self {
        self.y_flipped = Some(y_flipped);
        self.apply_y_flipped();
        self
    }

    fn apply_y_flipped(&self) {
        let (Some(y_flipped), Some(scroll_handle)) = (self.y_flipped, &self.scroll_handle) else {
            return;
        };
        let mut scroll_state = scroll_handle.0.borrow_mut();
        if scroll_state.y_flipped != y_flipped {
            if scroll_state.last_item_size.is_some() {
                scroll_state.base_handle.flip_vertical_offset();
            } else {
                scroll_state
                    .base_handle
                    .set_initial_vertical_flip(y_flipped);
            }
            scroll_state.y_flipped = y_flipped;
        }
    }
}

impl InteractiveElement for UniformList {
    fn interactivity(&mut self) -> &mut crate::Interactivity {
        self.interactivity.discard_resolved_style();
        &mut self.interactivity
    }
}

#[cfg(test)]
mod test {
    use crate::{
        AppContext, Context, FocusHandle, InteractiveElement, IntoElement, ListSizingBehavior,
        ParentElement, Pixels, Render, ScrollStrategy, StatefulInteractiveElement, Styled,
        TestAppContext, UniformListScrollHandle, VisualTestContext, Window, canvas, div, point, px,
        size, uniform_list,
    };
    use std::{cell::RefCell, rc::Rc};

    struct TestList {
        handle: UniformListScrollHandle,
        count: usize,
        row: Pixels,
        padding: Pixels,
        flipped: bool,
        rows: Rc<RefCell<Vec<(usize, Pixels)>>>,
    }

    impl Render for TestList {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let rows = self.rows.clone();
            let row = self.row;
            uniform_list("entries", self.count, move |range, _, _| {
                range
                    .map(|index| {
                        let rows = rows.clone();
                        canvas(
                            move |bounds, _, _| rows.borrow_mut().push((index, bounds.origin.y)),
                            |_, _, _, _| {},
                        )
                        .h(row)
                        .w_full()
                    })
                    .collect()
            })
            .track_scroll(&self.handle)
            .y_flipped(self.flipped)
            .py(self.padding)
            .size_full()
        }
    }

    fn draw_list(
        cx: &mut VisualTestContext,
        handle: &UniformListScrollHandle,
        count: usize,
        height: Pixels,
        row: Pixels,
        flipped: bool,
    ) -> Vec<(usize, Pixels)> {
        let rows = Rc::new(RefCell::new(Vec::new()));
        cx.draw(point(px(0.), px(0.)), size(px(100.), height), |_, cx| {
            cx.new(|_| TestList {
                handle: handle.clone(),
                count,
                row,
                padding: px(0.),
                flipped,
                rows: rows.clone(),
            })
            .into_any_element()
        });
        let rows = rows.take();
        let base = handle.0.borrow().base_handle.clone();
        assert_eq!(
            handle.logical_scroll_top_index(),
            rows.first().map_or(0, |row| row.0)
        );
        assert_eq!(base.children_count(), count);
        assert_eq!(base.bounds_for_item(count), None);
        if let (Some(&(first, top)), Some(&(last, bottom))) = (rows.first(), rows.last()) {
            assert_eq!(base.logical_scroll_top(), (first, top));
            assert_eq!(base.logical_scroll_bottom(), (last, bottom + row - height));
        }
        rows
    }

    #[gpui::test]
    fn uniform_rows_stay_adjacent_at_fractional_scale(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window, _| window.set_scale_factor(1.5));
        let handle = UniformListScrollHandle::new();
        // One logical pixel of scrolling is one and a half device pixels.
        handle
            .0
            .borrow()
            .base_handle
            .set_offset(point(px(0.), px(-1.)));
        let rows = Rc::new(RefCell::new(Vec::new()));
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(400.)), |_, cx| {
            cx.new(|_| TestList {
                handle,
                count: 100,
                row: px(35. / 1.5),
                padding: px(0.),
                flipped: false,
                rows: rows.clone(),
            })
            .into_any_element()
        });
        let distances = rows
            .borrow()
            .windows(2)
            .map(|rows| (f32::from(rows[1].1 - rows[0].1) * 1.5).round())
            .collect::<Vec<_>>();
        assert_eq!(distances, vec![35.; distances.len()]);
    }

    #[gpui::test]
    fn uniform_row_bounds_include_padding_and_origin(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let handle = UniformListScrollHandle::new();
        let base = handle.0.borrow().base_handle.clone();
        base.set_offset(point(px(0.), px(-46.)));
        cx.draw(point(px(3.), px(40.)), size(px(100.), px(100.)), |_, cx| {
            cx.new(|_| TestList {
                handle,
                count: 100,
                row: px(20.),
                padding: px(10.),
                flipped: false,
                rows: Rc::default(),
            })
            .into_any_element()
        });
        assert_eq!(
            base.bounds_for_item(1).unwrap().origin,
            point(px(3.), px(70.))
        );
        assert_eq!(base.logical_scroll_top(), (1, px(-16.)));
        assert_eq!(base.logical_scroll_bottom(), (6, px(4.)));
        base.set_offset(point(px(0.), px(-36.)));
        assert_eq!(base.logical_scroll_bottom(), (6, px(14.)));
    }

    #[gpui::test]
    fn rows_are_rendered_behind_both_paddings(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let handle = UniformListScrollHandle::new();
        let base = handle.0.borrow().base_handle.clone();
        // The 20px paddings leave room for three rows, and show one more on each side.
        for (offset, visible) in [(0., 0..4), (-20., 0..5), (-100., 4..9)] {
            base.set_offset(point(px(0.), px(offset)));
            let rows = Rc::new(RefCell::new(Vec::new()));
            cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, cx| {
                cx.new(|_| TestList {
                    handle: handle.clone(),
                    count: 100,
                    row: px(20.),
                    padding: px(20.),
                    flipped: false,
                    rows: rows.clone(),
                })
                .into_any_element()
            });
            let rows: Vec<_> = rows.take().into_iter().map(|(index, _)| index).collect();
            assert_eq!(rows, visible.collect::<Vec<_>>());
        }
    }

    #[gpui::test]
    fn scroll_to_item_respects_rows_visible_in_padding(cx: &mut TestAppContext) {
        use ScrollStrategy::{Bottom, Center, Nearest, Top};

        let cx = cx.add_empty_window();
        for flipped in [false, true] {
            let handle = UniformListScrollHandle::new();
            let base = handle.0.borrow().base_handle.clone();
            let index_at = |row| if flipped { 9 - row } else { row };
            let draw = |cx: &mut VisualTestContext, row, padding| {
                let rows = Rc::new(RefCell::new(Vec::new()));
                cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, cx| {
                    cx.new(|_| TestList {
                        handle: handle.clone(),
                        count: 10,
                        row: px(row),
                        padding: px(padding),
                        flipped,
                        rows: rows.clone(),
                    })
                    .into_any_element()
                });
                rows.take()
            };
            draw(cx, 20., 20.);

            for (row, offset, y) in [(0, -15., 5.), (4, -25., 75.)] {
                for strategy in [Top, Center, Bottom, Nearest] {
                    base.set_offset(point(px(0.), px(offset)));
                    handle.scroll_to_item(index_at(row), strategy);
                    assert!(draw(cx, 20., 20.).contains(&(index_at(row), px(y))));
                    assert_eq!(
                        base.offset().y,
                        px(offset),
                        "{strategy:?}, flipped={flipped}"
                    );
                }
            }

            for (row, offset, y) in [(0, -25., 0.), (4, -15., 80.)] {
                base.set_offset(point(px(0.), px(offset)));
                handle.scroll_to_item(index_at(row), Nearest);
                assert!(draw(cx, 20., 20.).contains(&(index_at(row), px(y))));
                assert_eq!(base.offset().y, px(-20.));
            }

            for (strategy, y) in [(Top, 20.), (Center, 40.), (Bottom, 60.)] {
                base.set_offset(point(px(0.), px(-45.)));
                handle.scroll_to_item_strict(index_at(4), strategy);
                assert!(draw(cx, 20., 20.).contains(&(index_at(4), px(y))));
            }
            base.set_offset(point(px(0.), px(-45.)));
            handle.scroll_to_item_with_offset(index_at(2), Nearest, 1);
            assert!(draw(cx, 20., 20.).contains(&(index_at(2), px(40.))));

            base.set_offset(point(px(0.), px(-130.)));
            handle.scroll_to_bottom();
            assert_eq!(draw(cx, 20., 20.).last(), Some(&(index_at(9), px(60.))));
            assert_eq!(handle.is_scrolled_to_end(), Some(true));

            base.set_offset(point(px(0.), px(-145.)));
            handle.scroll_to_item(index_at(1), Nearest);
            assert!(draw(cx, 120., 20.).contains(&(index_at(1), px(-5.))));

            base.set_offset(point(px(0.), px(-25.)));
            handle.scroll_to_item(index_at(2), Nearest);
            assert!(draw(cx, 20., -20.).contains(&(index_at(2), px(0.))));
        }
    }

    #[gpui::test]
    fn list_style_changes_after_layout_reach_prepaint(cx: &mut TestAppContext) {
        use crate::Element;

        let cx = cx.add_empty_window();
        for via_interactivity in [false, true] {
            cx.draw(
                point(px(0.), px(0.)),
                size(px(100.), px(100.)),
                |window, cx| {
                    let mut list = uniform_list("entries", 1, |_, _, _| vec![div()])
                        .text_color(crate::black());
                    list.request_layout(None, None, window, cx);
                    if via_interactivity {
                        list.interactivity().base_style.text.color = Some(crate::red());
                    } else {
                        list.style().text.color = Some(crate::red());
                    }
                    canvas(
                        move |bounds, window, cx| {
                            list.interactivity.prepaint(
                                None,
                                None,
                                bounds,
                                bounds.size,
                                window,
                                cx,
                                |_, _, _, window, _| {
                                    assert_eq!(window.text_style().color, crate::red());
                                },
                            );
                        },
                        |_, _, _, _| {},
                    )
                },
            );
        }
    }

    #[gpui::test]
    fn infer_list_measures_once_per_draw(cx: &mut TestAppContext) {
        struct InferList {
            requests: Rc<RefCell<Vec<usize>>>,
            hidden: bool,
            focus: Option<FocusHandle>,
        }

        impl Render for InferList {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let requests = self.requests.clone();
                let list = uniform_list("entries", 100, move |range, _, _| {
                    requests.borrow_mut().push(range.len());
                    range.map(|_| div().h(px(20.))).collect()
                })
                .with_sizing_behavior(ListSizingBehavior::Infer)
                .size_full();
                if let Some(focus) = &self.focus {
                    list.track_focus(focus).focus(|style| style.hidden())
                } else if self.hidden {
                    list.hidden()
                } else {
                    list
                }
            }
        }

        let cx = cx.add_empty_window();
        let focus = cx.update(|window, cx| {
            let focus = cx.focus_handle();
            window.focus(&focus, cx);
            focus
        });
        let counts = [(false, None), (true, None), (true, Some(focus))].map(|(hidden, focus)| {
            let requests = Rc::new(RefCell::new(Vec::new()));
            cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, cx| {
                cx.new(|_| InferList {
                    requests: requests.clone(),
                    hidden,
                    focus,
                })
                .into_any_element()
            });
            let requests = requests.borrow();
            if hidden {
                requests.len()
            } else {
                assert!(requests.iter().any(|&len| len >= 5));
                requests.iter().filter(|&&len| len == 1).count()
            }
        });
        assert_eq!(counts, [1, 1, 1]);
    }

    #[gpui::test]
    fn auto_list_measures_once_per_draw(cx: &mut TestAppContext) {
        struct AutoList(Rc<RefCell<Vec<std::ops::Range<usize>>>>);

        impl Render for AutoList {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let requests = self.0.clone();
                uniform_list("entries", 100, move |range, _, _| {
                    requests.borrow_mut().push(range.clone());
                    range.map(|_| crate::div().h(px(20.))).collect()
                })
                .size_full()
            }
        }

        let cx = cx.add_empty_window();
        let requests = Rc::new(RefCell::new(Vec::new()));
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, cx| {
            cx.new(|_| AutoList(requests.clone())).into_any_element()
        });
        let requests = requests.borrow();
        assert_eq!(requests.iter().filter(|range| range.len() == 1).count(), 1);
        assert!(requests.iter().any(|range| range.len() >= 5));
    }

    #[gpui::test]
    fn unconstrained_rows_scroll_together_at_the_measured_width(cx: &mut TestAppContext) {
        use crate::{ListHorizontalSizingBehavior, ParentElement, div};

        struct Columns {
            handle: UniformListScrollHandle,
            ends: Rc<RefCell<Vec<Pixels>>>,
        }

        impl Render for Columns {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let ends = self.ends.clone();
                uniform_list("columns", 2, move |range, _, _| {
                    range
                        .map(|index| {
                            let ends = ends.clone();
                            let row = div().flex().justify_end().h(px(20.)).child(
                                canvas(
                                    move |bounds, _, _| ends.borrow_mut().push(bounds.right()),
                                    |_, _, _, _| {},
                                )
                                .size(px(10.)),
                            );
                            if index == 1 {
                                row.w(px(300.))
                            } else {
                                row.w_full()
                            }
                        })
                        .collect()
                })
                .with_width_from_item(Some(1))
                .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
                .track_scroll(&self.handle)
                .size_full()
            }
        }

        let cx = cx.add_empty_window();
        let handle = UniformListScrollHandle::new();
        let base = handle.0.borrow().base_handle.clone();
        let ends = Rc::new(RefCell::new(Vec::new()));
        let view = cx.new(|_| Columns {
            handle,
            ends: ends.clone(),
        });
        for offset in [0., -80., -200.] {
            base.set_offset(point(px(offset), px(0.)));
            cx.draw(point(px(0.), px(0.)), size(px(100.), px(40.)), |_, _| {
                view.clone().into_any_element()
            });
            assert_eq!(base.max_offset().x, px(200.));
            assert_eq!(ends.take(), [px(300. + offset); 2]);
        }
    }

    #[gpui::test]
    fn rows_are_measured_with_the_list_text_style(cx: &mut TestAppContext) {
        use crate::{ListSizingBehavior, ParentElement, div};

        struct StyledList {
            handle: UniformListScrollHandle,
            rows: Rc<RefCell<Vec<(Pixels, Pixels)>>>,
        }

        impl Render for StyledList {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let rows = self.rows.clone();
                uniform_list("entries", 3, move |range, _, _| {
                    range
                        .map(|_| {
                            let rows = rows.clone();
                            div().relative().child("row").child(
                                canvas(
                                    move |bounds, _, _| {
                                        rows.borrow_mut().push((bounds.top(), bounds.bottom()))
                                    },
                                    |_, _, _, _| {},
                                )
                                .absolute()
                                .top_0()
                                .size_full(),
                            )
                        })
                        .collect()
                })
                .with_sizing_behavior(ListSizingBehavior::Infer)
                .track_scroll(&self.handle)
                .line_height(px(40.))
                .w_full()
            }
        }

        let cx = cx.add_empty_window();
        let handle = UniformListScrollHandle::new();
        let rows = Rc::new(RefCell::new(Vec::new()));
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, cx| {
            cx.new(|_| StyledList {
                handle: handle.clone(),
                rows: rows.clone(),
            })
            .into_any_element()
        });

        let base = handle.0.borrow().base_handle.clone();
        assert_eq!(base.bounds().size.height, px(120.));
        assert_eq!(
            rows.take(),
            [(px(0.), px(40.)), (px(40.), px(80.)), (px(80.), px(120.))]
        );
    }

    #[gpui::test]
    fn base_handle_scrolls_to_unrendered_rows(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        for flipped in [false, true] {
            let handle = UniformListScrollHandle::new();
            let base = handle.0.borrow().base_handle.clone();
            let draw = |cx: &mut VisualTestContext| {
                draw_list(cx, &handle, 100, px(50.), px(12.5), flipped)
            };
            draw(cx);
            let target = if flipped { 59 } else { 40 };
            assert_eq!(base.bounds_for_item(target).unwrap().top(), px(500.));
            base.scroll_to_top_of_item(target);
            assert_eq!(draw(cx)[0], (target, px(0.)));
            base.set_offset(point(px(0.), px(-502.5)));
            assert_eq!(draw(cx)[0], (target, px(-2.5)));
            base.scroll_to_item(target);
            assert_eq!(draw(cx)[0], (target, px(0.)));
        }
    }

    #[gpui::test]
    fn bottom_offset_reserves_rows_below_the_target(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let handle = UniformListScrollHandle::new();
        let draw =
            |cx: &mut VisualTestContext| draw_list(cx, &handle, 100, px(100.), px(20.), false);

        handle.scroll_to_item(10, ScrollStrategy::Bottom);
        assert_eq!(draw(cx)[0], (6, px(0.)));
        handle.scroll_to_item_with_offset(10, ScrollStrategy::Bottom, 2);
        assert_eq!(draw(cx)[0], (8, px(0.)));
    }

    fn expected_first_row(
        strategy: ScrollStrategy,
        strict: bool,
        offset: usize,
        target: usize,
    ) -> usize {
        use ScrollStrategy::{Bottom, Center, Nearest, Top};

        let offset = offset.min(4);
        let slots = match strategy {
            Bottom => 0..5 - offset,
            Top | Center | Nearest => offset..5,
        };
        let visible = (slots.start + 5..slots.end + 5).contains(&target);
        if !strict && visible {
            return 5;
        }
        let slot = match strategy {
            Top => slots.start,
            Center => (slots.start + slots.end - 1) / 2,
            Bottom => slots.end - 1,
            Nearest => target.saturating_sub(5).clamp(slots.start, slots.end - 1),
        };
        target.saturating_sub(slot).min(10)
    }

    #[gpui::test]
    fn scrolling_matches_viewport(cx: &mut TestAppContext) {
        use ScrollStrategy::{Bottom, Center, Nearest, Top};

        let cx = cx.add_empty_window();
        for flipped in [false, true] {
            for row in [px(20.), px(12.5)] {
                let handle = UniformListScrollHandle::new();
                let draw =
                    |cx: &mut VisualTestContext| draw_list(cx, &handle, 15, row * 5, row, flipped);
                draw(cx);
                let index_at = |i| if flipped { 14 - i } else { i };
                let base = handle.0.borrow().base_handle.clone();
                for strategy in [Top, Center, Bottom, Nearest] {
                    for (strict, offset) in [
                        (false, 0),
                        (true, 0),
                        (false, 2),
                        (true, 2),
                        (false, 6),
                        (true, 6),
                    ] {
                        for target in 0..15 {
                            let index = index_at(target);
                            base.set_offset(point(px(0.), -(row * 5)));
                            match (strict, offset) {
                                (false, 0) => handle.scroll_to_item(index, strategy),
                                (true, 0) => handle.scroll_to_item_strict(index, strategy),
                                (false, _) => {
                                    handle.scroll_to_item_with_offset(index, strategy, offset)
                                }
                                (true, _) => handle
                                    .scroll_to_item_strict_with_offset(index, strategy, offset),
                            }
                            assert_eq!(handle.logical_scroll_top_index(), index);
                            let first = expected_first_row(strategy, strict, offset, target);
                            let expected = (0..5)
                                .map(|slot| (index_at(first + slot), row * slot))
                                .collect::<Vec<_>>();
                            assert_eq!(
                                draw(cx),
                                expected,
                                "{strategy:?} strict={strict} offset={offset} target={target} flipped={flipped} {row:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[gpui::test]
    fn scroll_to_bottom_in_flipped_list(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let handle = UniformListScrollHandle::new();
        let draw =
            |cx: &mut VisualTestContext| draw_list(cx, &handle, 100, px(100.), px(20.), true);
        handle.scroll_to_item(99, ScrollStrategy::Top);
        assert_eq!(draw(cx)[0], (99, px(0.)));
        handle.scroll_to_bottom();
        assert_eq!(draw(cx)[4], (0, px(80.)));
        assert_eq!(handle.is_scrolled_to_end(), Some(true));
    }

    struct FlipTestList {
        hidden: bool,
        handle: Option<UniformListScrollHandle>,
        flip: bool,
        count: usize,
        height: Pixels,
        rows: Rc<RefCell<Vec<(usize, Pixels)>>>,
    }

    impl Render for FlipTestList {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.rows.borrow_mut().clear();
            let rows = self.rows.clone();
            let list = uniform_list("entries", self.count, move |range, _, _| {
                range
                    .map(|index| {
                        let rows = rows.clone();
                        canvas(
                            move |bounds, _, _| rows.borrow_mut().push((index, bounds.origin.y)),
                            |_, _, _, _| {},
                        )
                        .h(px(10.))
                        .w_full()
                    })
                    .collect()
            })
            .y_flipped(self.flip)
            .w(px(100.))
            .h(self.height);
            let list = if self.hidden { list.hidden() } else { list };
            match &self.handle {
                Some(handle) => list.track_scroll(handle),
                None => list,
            }
        }
    }

    #[gpui::test]
    fn overriding_y_flipped_before_layout_respects_the_initial_position(cx: &mut TestAppContext) {
        struct Panel {
            handle: UniformListScrollHandle,
            scroll_to_bottom: bool,
        }
        impl Render for Panel {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let list = uniform_list("entries", 100, |range, _, _| {
                    range.map(|_| div().h(px(20.))).collect()
                })
                .track_scroll(&self.handle)
                .y_flipped(true);
                if self.scroll_to_bottom {
                    self.handle.0.borrow().base_handle.scroll_to_bottom();
                }
                list.y_flipped(false).w(px(100.)).h(px(60.))
            }
        }

        for (scroll_to_bottom, expected_top) in [(false, 0), (true, 97)] {
            let handle = UniformListScrollHandle::new();
            cx.add_window_view(|_, _| Panel {
                handle: handle.clone(),
                scroll_to_bottom,
            });
            assert_eq!(handle.logical_scroll_top_index(), expected_top);
        }
    }

    #[gpui::test]
    fn y_flipped_applies_before_track_scroll(cx: &mut TestAppContext) {
        let handle = UniformListScrollHandle::new();
        let rows = Rc::new(RefCell::new(Vec::new()));
        cx.add_window_view(|_, _| FlipTestList {
            hidden: false,
            handle: Some(handle.clone()),
            flip: true,
            count: 100,
            height: px(30.),
            rows: rows.clone(),
        });
        assert_eq!(*rows.borrow(), [(2, px(0.)), (1, px(10.)), (0, px(20.))]);
        assert!(handle.y_flipped());
    }

    #[gpui::test]
    fn y_flipped_without_track_scroll_preserves_scroll_across_frames(cx: &mut TestAppContext) {
        use crate::{ScrollDelta, ScrollEvent};

        let rows = Rc::new(RefCell::new(Vec::new()));
        let (view, cx) = cx.add_window_view(|_, _| FlipTestList {
            hidden: false,
            handle: None,
            flip: true,
            count: 100,
            height: px(30.),
            rows: rows.clone(),
        });
        assert_eq!(*rows.borrow(), [(2, px(0.)), (1, px(10.)), (0, px(20.))]);

        cx.simulate_event(ScrollEvent {
            position: point(px(50.), px(15.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(20.))),
            ..Default::default()
        });
        let scrolled = [(4, px(0.)), (3, px(10.)), (2, px(20.))];
        assert_eq!(*rows.borrow(), scrolled);

        for (flip, expected) in [
            (true, scrolled),
            (false, [(2, px(0.)), (3, px(10.)), (4, px(20.))]),
            (true, scrolled),
        ] {
            rows.borrow_mut().clear();
            view.update(cx, |view, cx| {
                view.flip = flip;
                cx.notify();
            });
            cx.run_until_parked();
            assert_eq!(*rows.borrow(), expected);
        }

        for hidden in [true, false] {
            view.update(cx, |view, cx| {
                view.hidden = hidden;
                cx.notify();
            });
            cx.run_until_parked();
            if hidden {
                assert!(rows.borrow().is_empty());
            } else {
                assert_eq!(*rows.borrow(), scrolled);
            }
        }
    }

    #[gpui::test]
    fn hidden_empty_list_clears_tracked_children(cx: &mut TestAppContext) {
        let handle = UniformListScrollHandle::new();
        let (view, cx) = cx.add_window_view(|_, _| FlipTestList {
            hidden: false,
            handle: Some(handle.clone()),
            flip: false,
            count: 100,
            height: px(30.),
            rows: Rc::default(),
        });
        assert_eq!(handle.0.borrow().base_handle.children_count(), 100);
        assert!(handle.0.borrow().base_handle.bounds_for_item(0).is_some());

        view.update(cx, |view, cx| {
            view.hidden = true;
            view.count = 0;
            cx.notify();
        });
        cx.run_until_parked();
        let state = handle.0.borrow();
        assert_eq!(state.base_handle.children_count(), 0);
        assert!(state.base_handle.bounds_for_item(0).is_none());
    }

    #[gpui::test]
    fn y_flipped_matches_tracked_layout_when_list_dimensions_change(cx: &mut TestAppContext) {
        for handle in [None, Some(UniformListScrollHandle::new())] {
            let tracked = handle.is_some();
            let rows = Rc::new(RefCell::new(Vec::new()));
            let (view, cx) = cx.add_window_view(|_, _| FlipTestList {
                hidden: false,
                handle,
                flip: true,
                count: 0,
                height: px(30.),
                rows: rows.clone(),
            });
            assert!(rows.borrow().is_empty());

            for (flip, count, height, expected_indices) in [
                (true, 100, 30., &[99, 98, 97][..]),
                (false, 102, 40., &[97, 98, 99, 100]),
                (true, 103, 30., &[101, 100, 99]),
            ] {
                rows.borrow_mut().clear();
                view.update(cx, |view, cx| {
                    view.flip = flip;
                    view.count = count;
                    view.height = px(height);
                    cx.notify();
                });
                cx.run_until_parked();
                let expected_rows = expected_indices
                    .iter()
                    .enumerate()
                    .map(|(slot, &index)| (index, px(10.) * slot))
                    .collect::<Vec<_>>();
                assert_eq!(
                    *rows.borrow(),
                    expected_rows,
                    "tracked={tracked}, flip={flip}, count={count}, height={height}"
                );
            }
        }
    }

    #[gpui::test]
    fn scroll_position_clamps_when_list_or_viewport_changes(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let handle = UniformListScrollHandle::new();
        handle.scroll_to_bottom();
        for (count, height, first, end) in [
            (100, 100., Some(95), Some(true)),
            (100, 200., Some(90), Some(true)),
            (12, 200., Some(2), Some(true)),
            (3, 200., Some(0), None),
            (0, 200., None, None),
            (100, 100., Some(0), Some(false)),
        ] {
            let rows = draw_list(cx, &handle, count, px(height), px(20.), false);
            assert_eq!(rows.first().map(|row| row.0), first);
            assert_eq!(handle.is_scrollable(), end.is_some());
            assert_eq!(handle.is_scrolled_to_end(), end);
        }
    }

    #[gpui::test]
    fn a_list_that_fits_is_not_scrollable_at_fractional_scale_factors(cx: &mut TestAppContext) {
        struct FittingList(UniformListScrollHandle, usize);
        impl Render for FittingList {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                uniform_list("entries", self.1, |range, _, _| {
                    range.map(|_| div().h(px(21.))).collect()
                })
                .with_sizing_behavior(ListSizingBehavior::Infer)
                .track_scroll(&self.0)
            }
        }

        let cx = cx.add_empty_window();
        for scale_factor in [1.25, 1.5, 1.75] {
            cx.update(|window, _| window.set_scale_factor(scale_factor));
            for count in 1..40 {
                let handle = UniformListScrollHandle::new();
                cx.draw(point(px(0.), px(0.)), size(px(100.), px(1000.)), |_, cx| {
                    cx.new(|_| FittingList(handle.clone(), count))
                        .into_any_element()
                });
                assert!(!handle.is_scrollable(), "{count} rows at {scale_factor}x");
            }
        }
    }

    #[gpui::test]
    fn dragging_the_scrollbar_to_the_end_is_scrolled_to_end(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window, _| window.set_scale_factor(1.5));
        for count in 100..140 {
            let handle = UniformListScrollHandle::new();
            let draw = |cx: &mut VisualTestContext| {
                cx.draw(point(px(0.), px(0.)), size(px(100.), px(400.)), |_, cx| {
                    cx.new(|_| TestList {
                        handle: handle.clone(),
                        count,
                        row: px(35. / 1.5),
                        padding: px(0.),
                        flipped: false,
                        rows: Default::default(),
                    })
                    .into_any_element()
                });
            };
            draw(cx);
            assert_eq!(handle.is_scrolled_to_end(), Some(false));

            // A scrollbar only knows the offsets in `Pixels`.
            let base = handle.0.borrow().base_handle.clone();
            base.set_offset(point(px(0.), -base.max_offset().y));
            draw(cx);
            assert_eq!(handle.is_scrolled_to_end(), Some(true), "{count} rows");
        }
    }

    #[gpui::test]
    fn nearest_scroll_stays_inside_a_row_taller_than_the_viewport(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let handle = UniformListScrollHandle::new();
        let draw = |cx: &mut VisualTestContext| draw_list(cx, &handle, 5, px(60.), px(100.), false);

        handle.scroll_to_item_strict(2, ScrollStrategy::Center);
        assert_eq!(draw(cx), [(2, px(-20.))]);
        for (target, top) in [(2, -20.), (3, 0.), (3, 0.), (2, -40.), (2, -40.)] {
            handle.scroll_to_item(target, ScrollStrategy::Nearest);
            assert_eq!(draw(cx), [(target, px(top))]);
        }
    }

    #[gpui::test]
    fn nearest_scroll_keeps_the_target_visible_when_the_offset_no_longer_fits(
        cx: &mut TestAppContext,
    ) {
        let cx = cx.add_empty_window();
        let handle = UniformListScrollHandle::new();
        let draw = |cx: &mut VisualTestContext, height| {
            handle.scroll_to_item_with_offset(6, ScrollStrategy::Nearest, 3);
            draw_list(cx, &handle, 10, px(height), px(20.), false)
        };

        assert_eq!(draw(cx, 100.).last(), Some(&(6, px(80.))));
        assert_eq!(draw(cx, 60.).last(), Some(&(6, px(40.))));
        assert_eq!(draw(cx, 60.).last(), Some(&(6, px(40.))));
    }

    #[gpui::test]
    fn test_scroll_strategy_nearest(cx: &mut TestAppContext) {
        use crate::{
            Context, FocusHandle, ScrollStrategy, UniformListScrollHandle, Window, div, prelude::*,
            px, uniform_list,
        };
        use std::ops::Range;

        actions!(example, [SelectNext, SelectPrev]);

        struct TestView {
            index: usize,
            length: usize,
            scroll_handle: UniformListScrollHandle,
            focus_handle: FocusHandle,
            visible_range: Range<usize>,
        }

        impl TestView {
            fn select_next(&mut self, _: &SelectNext, window: &mut Window, _: &mut Context<Self>) {
                if self.index + 1 == self.length {
                    self.index = 0
                } else {
                    self.index += 1;
                }
                self.scroll_handle
                    .scroll_to_item(self.index, ScrollStrategy::Nearest);
                window.refresh();
            }

            fn select_previous(
                &mut self,
                _: &SelectPrev,
                window: &mut Window,
                _: &mut Context<Self>,
            ) {
                if self.index == 0 {
                    self.index = self.length - 1
                } else {
                    self.index -= 1;
                }
                self.scroll_handle
                    .scroll_to_item(self.index, ScrollStrategy::Nearest);
                window.refresh();
            }
        }

        impl Render for TestView {
            fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div()
                    .id("list-example")
                    .track_focus(&self.focus_handle)
                    .on_action(cx.listener(Self::select_next))
                    .on_action(cx.listener(Self::select_previous))
                    .size_full()
                    .child(
                        uniform_list(
                            "entries",
                            self.length,
                            cx.processor(|this, range: Range<usize>, _window, _cx| {
                                this.visible_range = range.clone();
                                range
                                    .map(|ix| div().id(ix).h(px(20.0)).child(format!("Item {ix}")))
                                    .collect()
                            }),
                        )
                        .track_scroll(&self.scroll_handle)
                        .h(px(200.0)),
                    )
            }
        }

        let (view, cx) = cx.add_window_view(|window, cx| {
            let focus_handle = cx.focus_handle();
            window.focus(&focus_handle, cx);
            TestView {
                scroll_handle: UniformListScrollHandle::new(),
                index: 0,
                focus_handle,
                length: 47,
                visible_range: 0..0,
            }
        });

        // 10 out of 47 items are visible

        // First 9 times selecting next item does not scroll
        for ix in 1..10 {
            cx.dispatch_action(SelectNext);
            view.read_with(cx, |view, _| {
                assert_eq!(view.index, ix);
                assert_eq!(view.visible_range, 0..10);
            })
        }

        // Now each time the list scrolls down by 1
        for ix in 10..47 {
            cx.dispatch_action(SelectNext);
            view.read_with(cx, |view, _| {
                assert_eq!(view.index, ix);
                assert_eq!(view.visible_range, ix - 9..ix + 1);
            })
        }

        // After the last item we move back to the start
        cx.dispatch_action(SelectNext);
        view.read_with(cx, |view, _| {
            assert_eq!(view.index, 0);
            assert_eq!(view.visible_range, 0..10);
        });

        // Return to the last element
        cx.dispatch_action(SelectPrev);
        view.read_with(cx, |view, _| {
            assert_eq!(view.index, 46);
            assert_eq!(view.visible_range, 37..47);
        });

        // First 9 times selecting previous does not scroll
        for ix in (37..46).rev() {
            cx.dispatch_action(SelectPrev);
            view.read_with(cx, |view, _| {
                assert_eq!(view.index, ix);
                assert_eq!(view.visible_range, 37..47);
            })
        }

        // Now each time the list scrolls up by 1
        for ix in (0..37).rev() {
            cx.dispatch_action(SelectPrev);
            view.read_with(cx, |view, _| {
                assert_eq!(view.index, ix);
                assert_eq!(view.visible_range, ix..ix + 10);
            })
        }
    }

    fn wheel(cx: &mut VisualTestContext, delta: Pixels) {
        cx.simulate_event(crate::ScrollEvent {
            position: point(px(50.), px(50.)),
            delta: crate::ScrollDelta::Pixels(point(px(0.), delta)),
            touch_phase: crate::TouchPhase::Moved,
            ..Default::default()
        });
    }

    #[gpui::test]
    fn hidden_overflow_uses_only_programmatic_scrolling(cx: &mut TestAppContext) {
        struct ClippedList {
            handle: Option<UniformListScrollHandle>,
            flipped: bool,
            rows: Rc<RefCell<Vec<usize>>>,
        }

        impl Render for ClippedList {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let rows = self.rows.clone();
                let list = uniform_list("entries", 100, move |range, _, _| {
                    range
                        .map(|index| {
                            let rows = rows.clone();
                            canvas(
                                move |_, _, _| rows.borrow_mut().push(index),
                                |_, _, _, _| {},
                            )
                            .h(px(20.))
                            .w_full()
                        })
                        .collect()
                })
                .overflow_hidden()
                .y_flipped(self.flipped)
                .w_full()
                .h(px(60.));
                match &self.handle {
                    Some(handle) => list.track_scroll(handle),
                    None => list,
                }
            }
        }

        let cx = cx.add_empty_window();
        let draw = |cx: &mut VisualTestContext, handle: Option<&UniformListScrollHandle>| {
            let rows = Rc::new(RefCell::new(Vec::new()));
            cx.draw(point(px(0.), px(0.)), size(px(100.), px(60.)), |_, cx| {
                cx.new(|_| ClippedList {
                    handle: handle.cloned(),
                    flipped: false,
                    rows: rows.clone(),
                })
                .into_any_element()
            });
            rows.take()
        };

        assert_eq!(draw(cx, None), [0, 1, 2]);
        wheel(cx, px(-20.));
        assert_eq!(draw(cx, None), [0, 1, 2]);

        let handle = UniformListScrollHandle::new();
        handle.scroll_to_item_strict(7, ScrollStrategy::Top);
        assert_eq!(draw(cx, Some(&handle)), [7, 8, 9]);
        wheel(cx, px(-20.));
        assert_eq!(draw(cx, Some(&handle)), [7, 8, 9]);

        let rows = Rc::new(RefCell::new(Vec::new()));
        let flipped = cx.new(|_| ClippedList {
            handle: None,
            flipped: true,
            rows: rows.clone(),
        });
        for _ in 0..2 {
            cx.draw(point(px(0.), px(0.)), size(px(100.), px(60.)), |_, _| {
                flipped.clone().into_any_element()
            });
            assert_eq!(rows.take(), [2, 1, 0]);
        }
    }

    #[gpui::test]
    fn hidden_list_leaves_out_its_rows(cx: &mut TestAppContext) {
        struct TabbedLists {
            outside: FocusHandle,
            rows: Vec<FocusHandle>,
            hidden: bool,
        }

        impl Render for TabbedLists {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let rows = self.rows.clone();
                let list = uniform_list("rows", rows.len(), move |range, _, _| {
                    range
                        .map(|index| {
                            div()
                                .id(index)
                                .role(accesskit::Role::ListItem)
                                .track_focus(&rows[index])
                                .h(px(20.))
                                .w_full()
                        })
                        .collect()
                })
                .w_full()
                .h(px(60.));
                div()
                    .size_full()
                    .child(if self.hidden { list.hidden() } else { list })
                    .child(div().id("outside").track_focus(&self.outside).size(px(20.)))
            }
        }

        let (view, cx) = cx.add_window_view(|_, cx| TabbedLists {
            outside: cx.focus_handle().tab_stop(true),
            rows: (0..100).map(|_| cx.focus_handle().tab_stop(true)).collect(),
            hidden: false,
        });
        cx.simulate_accessibility_activation();
        cx.run_until_parked();
        let row_nodes = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                let nodes = &window.last_a11y_tree_update().unwrap().nodes;
                nodes
                    .iter()
                    .filter(|(_, node)| node.role() == accesskit::Role::ListItem)
                    .count()
            })
        };
        // The list now starts in the middle of a row.
        wheel(cx, px(-30.));
        assert_eq!(row_nodes(cx), 4);

        view.update(cx, |view, cx| {
            view.hidden = true;
            cx.notify();
        });
        assert_eq!(row_nodes(cx), 0);
        let outside = view.read_with(cx, |view, _| view.outside.clone());
        cx.update(|window, cx| {
            window.focus(&outside, cx);
            window.focus_next(cx);
            assert_eq!(window.focused(cx), Some(outside));
        });

        view.update(cx, |view, cx| {
            view.hidden = false;
            cx.notify();
        });
        assert_eq!(row_nodes(cx), 4);
    }

    #[gpui::test]
    fn small_wheel_deltas_move_distant_rows(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window, _| window.set_scale_factor(4.));
        let handle = UniformListScrollHandle::new();
        let base = handle.0.borrow().base_handle.clone();
        let draw = |cx: &mut VisualTestContext| {
            draw_list(cx, &handle, 1_000_000, px(400.), px(32.), false)
        };
        for (row, step) in [
            (300_000, 1.),
            (524_288, 1.),
            (600_000, 1.),
            (999_970, 1.),
            (100_000, 0.25),
            (300_000, 0.25),
        ] {
            let start = px(-(row as f32 * 32.));
            base.set_offset(point(px(0.), start));
            assert_eq!(draw(cx)[0], (row, px(0.)));
            wheel(cx, px(-step));
            assert_eq!(draw(cx)[0], (row, px(-step)));
            for _ in 1..(64. / step) as usize {
                wheel(cx, px(-step));
            }
            assert_eq!(base.offset().y, start - px(64.));
            assert_eq!(draw(cx)[0], (row + 2, px(0.)));
        }
    }

    #[gpui::test]
    fn distant_scroll_targets_preserve_row_boundaries(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let handle = UniformListScrollHandle::new();
        let base = handle.0.borrow().base_handle.clone();
        let draw = |cx: &mut VisualTestContext| {
            draw_list(cx, &handle, 10_000_001, px(199.), px(24.), false)
        };
        handle.scroll_to_item(9_000_001, ScrollStrategy::Top);
        assert_eq!(draw(cx)[0], (9_000_001, px(0.)));
        base.scroll_to_top_of_item(9_000_003);
        assert_eq!(draw(cx)[0], (9_000_003, px(0.)));
        let flipped = draw_list(cx, &handle, 10_000_001, px(199.), px(24.), true);
        assert_eq!(flipped[0], (9_000_011, px(-17.)));
        assert_eq!(draw(cx)[0], (9_000_003, px(0.)));
        handle.scroll_to_bottom();
        assert_eq!(draw(cx)[0], (9_999_992, px(-17.)));
        assert_eq!(handle.is_scrolled_to_end(), Some(true));
        wheel(cx, px(1.));
        assert_eq!(draw(cx)[0], (9_999_992, px(-16.)));
        assert_eq!(handle.is_scrolled_to_end(), Some(false));
        wheel(cx, px(-2.));
        assert_eq!(draw(cx)[0], (9_999_992, px(-17.)));
        assert_eq!(handle.is_scrolled_to_end(), Some(true));
    }

    #[gpui::test]
    fn test_item_positions_far_down_long_list(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let handle = UniformListScrollHandle::new();

        // Past 2^27px, f32 can only represent multiples of 16px. This offset is 16px into item
        // 9_000_002, and the items must still be laid out 24px apart from that point.
        handle
            .0
            .borrow()
            .base_handle
            .set_offset(point(px(0.0), px(-216_000_064.0)));
        let item_tops = draw_list(cx, &handle, 10_000_000, px(200.), px(24.), false);
        let expected_tops = (9_000_002..9_000_011)
            .map(|ix| (ix, px(-16.0 + 24.0 * (ix - 9_000_002) as f32)))
            .collect::<Vec<_>>();
        assert_eq!(item_tops, expected_tops);
    }

    #[gpui::test]
    fn scroll_requests_wait_for_rows_with_height(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        for flipped in [false, true] {
            for target in [Some(50), None] {
                let handle = UniformListScrollHandle::new();
                let expected = if let Some(index) = target {
                    handle.scroll_to_item(index, ScrollStrategy::Bottom);
                    index
                } else {
                    handle.scroll_to_bottom();
                    if flipped { 0 } else { 99 }
                };
                let rows = Rc::new(RefCell::new(Vec::new()));
                cx.draw(point(px(0.), px(0.)), size(px(100.), px(60.)), |_, cx| {
                    cx.new(|_| TestList {
                        handle: handle.clone(),
                        count: 100,
                        row: px(0.),
                        padding: px(0.),
                        flipped,
                        rows: rows.clone(),
                    })
                    .into_any_element()
                });
                assert!(rows.borrow().is_empty());

                let rows = draw_list(cx, &handle, 100, px(60.), px(20.), flipped);
                assert_eq!(rows.last(), Some(&(expected, px(40.))));
            }
        }
    }

    #[gpui::test]
    fn scroll_request_waits_for_a_list_that_can_apply_it(cx: &mut TestAppContext) {
        struct Panel {
            handle: UniformListScrollHandle,
            count: usize,
            hidden: bool,
            rows: Rc<RefCell<Vec<usize>>>,
        }

        impl Render for Panel {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let rows = self.rows.clone();
                let list = uniform_list("entries", self.count, move |range, _, _| {
                    range
                        .map(|index| {
                            let rows = rows.clone();
                            canvas(
                                move |_, _, _| rows.borrow_mut().push(index),
                                |_, _, _, _| {},
                            )
                            .h(px(20.))
                            .w_full()
                        })
                        .collect()
                })
                .track_scroll(&self.handle)
                .w_full()
                .h(px(60.));
                if self.hidden { list.hidden() } else { list }
            }
        }

        let cx = cx.add_empty_window();
        let draw = |cx: &mut VisualTestContext,
                    handle: &UniformListScrollHandle,
                    count: usize,
                    hidden: bool| {
            let rows = Rc::new(RefCell::new(Vec::new()));
            cx.draw(point(px(0.), px(0.)), size(px(100.), px(60.)), |_, cx| {
                cx.new(|_| Panel {
                    handle: handle.clone(),
                    count,
                    hidden,
                    rows: rows.clone(),
                })
                .into_any_element()
            });
            rows.take()
        };

        // Rows that have not loaded yet.
        let handle = UniformListScrollHandle::new();
        handle.scroll_to_item(50, ScrollStrategy::Bottom);
        draw(cx, &handle, 0, false);
        assert_eq!(draw(cx, &handle, 100, false), [48, 49, 50]);

        // A list in a hidden tab.
        let handle = UniformListScrollHandle::new();
        handle.scroll_to_item(50, ScrollStrategy::Bottom);
        draw(cx, &handle, 100, true);
        assert_eq!(draw(cx, &handle, 100, false), [48, 49, 50]);
    }
}
