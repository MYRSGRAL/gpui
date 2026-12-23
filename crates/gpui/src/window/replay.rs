use crate::app::AccessRecording;
use crate::window::frame_records::FrameRecordId;
use crate::{
    AnyElement, App, AvailableSpace, Bounds, ContentMask, EntityId, GlobalElementId, Pixels,
    SharedString, Size, TextStyle, Window, WindowAppearance,
};

/// What [`Window::prepaint_view`] leaves for [`Window::paint_view`].
pub struct PrepaintedView {
    /// `None` when the previous frame's output is reused.
    pub(crate) element: Option<AnyElement>,
    /// Where a cached view is recorded. A view shown in several places can have the same
    /// element state in all of them, which only keeps the record of the last one.
    record: Option<FrameRecordId>,
}

impl PrepaintedView {
    pub(crate) fn uncached(element: AnyElement) -> Self {
        Self {
            element: Some(element),
            record: None,
        }
    }
}

struct ViewRecording {
    record: FrameRecordId,
    cache_key: Option<ViewCacheKey>,
    deferred_parent_depth: Option<u32>,
    /// Reads from both phases, restored during prepaint replay so the window stays subscribed.
    accessed_entities: AccessRecording,
}

#[derive(PartialEq)]
struct ViewCacheKey {
    bounds: Bounds<Pixels>,
    content_mask: ContentMask<Pixels>,
    content_clip_end: Option<crate::Point<Pixels>>,
    text_style: TextStyle,
    appearance: WindowAppearance,
    image_cache_id: Option<EntityId>,
    rem_size: Pixels,
    /// Stored as bits so that a NaN opacity still matches itself.
    opacity_bits: u32,
    font_generation: usize,
}

impl Window {
    fn deferred_groups_match(
        &self,
        record: FrameRecordId,
        parent_depth: u32,
        inherited: &dyn Fn(&SharedString) -> Option<bool>,
    ) -> bool {
        let frame = &self.rendered_frame;
        frame.records.deferred_groups_match(record, |id| {
            let draw = &frame.deferred_draws[id];
            let Some(record) = draw.record else {
                return false;
            };
            let lookup = |name: &SharedString| {
                draw.groups
                    .iter()
                    .rev()
                    .find(|group| group.depth > parent_depth && group.name == *name)
                    .map(|group| group.contains_mouse)
                    .or_else(|| inherited(name))
            };
            frame
                .records
                .outer_groups_match(record, 0, &|id| id.is_hovered(self), &|name| {
                    lookup(name).map(|inside| (0, inside))
                })
                && self.deferred_groups_match(record, 0, &lookup)
        })
    }

    #[inline(never)]
    pub(crate) fn prepaint_view(
        &mut self,
        entity_id: EntityId,
        global_id: Option<&GlobalElementId>,
        bounds: Bounds<Pixels>,
        element: &mut Option<AnyElement>,
        cx: &mut App,
        render: &mut dyn FnMut(&mut Window, &mut App) -> AnyElement,
    ) -> PrepaintedView {
        self.set_view_id(entity_id);
        self.with_rendered_view(entity_id, |window| {
            if let Some(mut element) = element.take() {
                element.prepaint(window, cx);
                return PrepaintedView::uncached(element);
            }

            window.with_element_state_mut::<ViewRecording, _>(global_id.unwrap(), |slot, window| {
                let cache_key = ViewCacheKey {
                    bounds,
                    content_mask: window.content_mask(),
                    content_clip_end: window.content_clip_end,
                    text_style: window.text_style(),
                    appearance: window.appearance(),
                    image_cache_id: window
                        .image_cache_stack
                        .last()
                        .map(|cache| cache.entity_id()),
                    rem_size: window.rem_size(),
                    opacity_bits: window.element_opacity().to_bits(),
                    font_generation: window.text_system().font_generation(),
                };

                if let Some(recording) = slot.as_ref()
                    && window.rendered_frame.records.is_reusable(recording.record)
                    && recording.cache_key.as_ref() == Some(&cache_key)
                    && window.outer_groups_match(recording.record)
                    && !window.refreshing
                    // What the recording deferred must not be drawn.
                    && !window.in_invisible_element
                    && !window.is_a11y_active()
                    && !window.is_view_dirty(entity_id)
                    && recording.deferred_parent_depth.is_none_or(|depth| {
                        depth == window.rendered_frame.records.depth() as u32
                            && window.deferred_groups_match(recording.record, depth, &|name| {
                                window
                                    .prepaint_group_hover
                                    .iter()
                                    .rev()
                                    .find(|group| group.name == *name)
                                    .map(|group| group.contains_mouse)
                            })
                    })
                {
                    window.reuse_prepaint_record(recording.record);
                    cx.replay_accessed_entities(&recording.accessed_entities);
                    return PrepaintedView {
                        element: None,
                        record: Some(recording.record),
                    };
                }

                let first_draw = window.rendered_frame.active_deferred_draws.len();
                let (record, (element, accessed_entities)) = window.record_prepaint(|window| {
                    cx.detect_accessed_entities(|cx| {
                        let mut element = render(window, cx);
                        element.layout_as_root(
                            Size::<AvailableSpace>::from(bounds.size),
                            window,
                            cx,
                        );
                        element.prepaint_at(bounds.origin, window, cx);
                        element
                    })
                });

                *slot = Some(ViewRecording {
                    record,
                    cache_key: Some(cache_key),
                    deferred_parent_depth: (window.rendered_frame.active_deferred_draws.len()
                        > first_draw)
                        .then(|| window.rendered_frame.records.depth() as u32),
                    accessed_entities,
                });
                PrepaintedView {
                    element: Some(element),
                    record: Some(record),
                }
            })
        })
    }

    #[inline(never)]
    pub(crate) fn paint_view(
        &mut self,
        entity_id: EntityId,
        global_id: Option<&GlobalElementId>,
        prepainted: &mut PrepaintedView,
        cx: &mut App,
    ) {
        let PrepaintedView { element, record } = prepainted;
        self.with_rendered_view(entity_id, |window| {
            let Some(record) = *record else {
                element.as_mut().unwrap().paint(window, cx);
                return;
            };

            window.with_element_state_mut::<ViewRecording, _>(
                global_id.unwrap(),
                |recording, window| {
                    // Another place that shows the view may have replaced this one's recording.
                    let recording = recording
                        .as_mut()
                        .filter(|recording| recording.record == record);

                    // Hover and drag-over styles use the current frame's hit test, which isn't
                    // known until prepaint finishes.
                    let opacity_changed = recording
                        .as_ref()
                        .and_then(|recording| recording.cache_key.as_ref())
                        .is_none_or(|key| key.opacity_bits != window.element_opacity().to_bits());
                    if let Some(element) = element {
                        window.record_paint(record, |window| {
                            let paint = |cx: &mut App| element.paint(window, cx);
                            match &recording {
                                Some(recording) => {
                                    cx.extend_accessed_entities(&recording.accessed_entities, paint)
                                }
                                None => cx.detect_accessed_entities(paint).0,
                            }
                        });
                        if opacity_changed && let Some(recording) = recording {
                            recording.cache_key = None;
                        }
                    } else {
                        window.reuse_paint_record(record);
                        window.rebind_reused_outer_groups(record, cx);
                        if opacity_changed {
                            window.request_animation_frame();
                        }
                    }
                },
            );
        });
    }
}
