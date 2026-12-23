//! A container query element, in the spirit of CSS container queries.
//! The element's own size is determined solely by its style and the space
//! offered by its parent.

use refineable::Refineable as _;

use crate::{
    AnyElement, App, AvailableSpace, Bounds, Display, Edges, Element, ElementId, GlobalElementId,
    InspectorElementId, IntoElement, LayoutId, Pixels, Size, Style, StyleRefinement, Styled,
    Visibility, Window, relative,
};

/// Construct a container query element with the given render callback.
/// The callback receives the size the element was assigned during layout, less
/// its border and padding, and returns the contents to display within it.
///
/// By default the element fills its parent (equivalent to `.size_full()`);
/// use the [`Styled`] methods to size it differently. Because the contents
/// don't exist until after layout, they cannot influence the element's size.
///
/// # Example
///
/// ```
/// # use gpui::{container_query, div, px, IntoElement, ParentElement};
/// container_query(|size, _window, _cx| {
///     if size.width < px(240.) {
///         div().child("Narrow layout")
///     } else {
///         div().child("Wide layout")
///     }
/// });
/// ```
pub fn container_query<E>(
    render: impl 'static + FnOnce(Size<Pixels>, &mut Window, &mut App) -> E,
) -> ContainerQuery
where
    E: IntoElement,
{
    let mut base_style = StyleRefinement::default();
    base_style.size.width = Some(relative(1.).into());
    base_style.size.height = Some(relative(1.).into());

    ContainerQuery {
        render: Some(Box::new(|size, window, cx| {
            render(size, window, cx).into_any_element()
        })),
        style: base_style,
    }
}

/// A container query element, created with [`container_query`].
pub struct ContainerQuery {
    render: Option<Box<dyn FnOnce(Size<Pixels>, &mut Window, &mut App) -> AnyElement>>,
    style: StyleRefinement,
}

impl Element for ContainerQuery {
    type RequestLayoutState = Style;
    type PrepaintState = Option<AnyElement>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.refine(&self.style);
        let layout_id = window.request_layout(style.clone(), [], cx);
        (layout_id, style)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        style: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<AnyElement> {
        if style.display == Display::None {
            return None;
        }
        let render = self.render.take()?;
        let (mut content_bounds, negative_padding) = window.element_content_layout();
        if style
            .border_color
            .is_some_and(|color| !color.is_transparent())
            && style.border_widths.any(|width| !width.is_zero())
        {
            // Отдельное округление рамки может сдвинуть её внутренний край.
            let border = window.element_border();
            let inside = bounds.extend(border.map(|width| -*width));
            let correction = |overlap: Pixels, border: Pixels, negative_padding: bool| {
                if border > Pixels::ZERO && !negative_padding {
                    -overlap.max(Pixels::ZERO)
                } else {
                    Pixels::ZERO
                }
            };
            let corrections = Edges {
                top: correction(
                    inside.top() - content_bounds.top(),
                    border.top,
                    negative_padding.top,
                ),
                right: correction(
                    content_bounds.right() - inside.right(),
                    border.right,
                    negative_padding.right,
                ),
                bottom: correction(
                    content_bounds.bottom() - inside.bottom(),
                    border.bottom,
                    negative_padding.bottom,
                ),
                left: correction(
                    inside.left() - content_bounds.left(),
                    border.left,
                    negative_padding.left,
                ),
            };
            if corrections.any(|correction| *correction < Pixels::ZERO) {
                content_bounds = window.pixel_snap_bounds(
                    content_bounds
                        .extend(corrections)
                        .map_size(|length| length.max(Pixels::ZERO)),
                );
            }
        }
        let clip = window.overflow_clip(bounds, style);
        let invisible = style.visibility == Visibility::Hidden;
        window.with_invisible_contents(invisible, |window| {
            window.with_element_opacity(style.opacity, |window| {
                window.with_text_style(style.text_style().cloned(), |window| {
                    window.with_content_clip(clip, |window| {
                        let mut child = render(content_bounds.size, window, cx);
                        child.layout_as_root(
                            content_bounds.size.map(AvailableSpace::Definite),
                            window,
                            cx,
                        );
                        child.prepaint_at(content_bounds.origin, window, cx);
                        Some(child)
                    })
                })
            })
        })
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        style: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(child) = prepaint else {
            return;
        };
        match style.visibility {
            Visibility::Visible => window.with_element_opacity(style.opacity, |window| {
                style.paint(bounds, window, cx, |window, cx| {
                    let clip = window.overflow_clip(bounds, style);
                    window.with_text_style(style.text_style().cloned(), |window| {
                        window.with_content_clip(clip, |window| child.paint(window, cx))
                    })
                });
            }),
            Visibility::Hidden => {}
        }
    }
}

impl Styled for ContainerQuery {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

#[cfg(test)]
mod tests {
    use super::ContainerQuery;
    use crate::{
        Bounds, ScaledPixels, TestAppContext, black, canvas, container_query, div, point,
        prelude::*, px, red, relative, rems, size,
    };
    use std::{cell::Cell, rc::Rc};

    #[gpui::test]
    fn query_styles_apply_to_the_element_and_its_contents(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let contents = Rc::new(Cell::new(None));
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
            let contents = contents.clone();
            container_query(move |_, _, _| {
                canvas(
                    |_, _, _| {},
                    move |_, _, window, _| {
                        contents.set(Some((
                            window.text_style().color,
                            window.element_opacity(),
                            window.content_mask().bounds.size,
                        )));
                    },
                )
            })
            .size(px(50.))
            .bg(black())
            .text_color(red())
            .opacity(0.5)
            .overflow_hidden()
        });
        assert_eq!(contents.get(), Some((red(), 0.5, size(px(50.), px(50.)))));
        cx.update(|window, _| {
            let [background] = window.rendered_frame.scene.quads.as_slice() else {
                panic!("expected only the background");
            };
            assert_eq!(background.background, black().opacity(0.5).into());
        });
    }

    #[gpui::test]
    fn contents_are_clipped_inside_a_border_rounded_to_device_pixels(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window, _| window.set_scale_factor(1.75));
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
            container_query(|_, _, _| div().size_full().bg(black()))
                .size(px(100.))
                .border_1()
                .border_color(red())
                .overflow_hidden()
        });
        cx.update(|window, _| {
            let mut quads = window.rendered_frame.scene.quads.iter();
            let contents = quads
                .find(|quad| quad.background == black().into())
                .expect("the contents should be painted");
            // The border is 1.75 device pixels wide, painted as 2.
            assert_eq!(
                contents.content_mask.bounds,
                Bounds::new(point(2., 2.), size(171., 171.)).map(ScaledPixels)
            );
        });
    }

    #[gpui::test]
    fn contents_fit_inside_the_border_and_padding(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let queried_size = Rc::new(Cell::new(None));
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
            let queried_size = queried_size.clone();
            container_query(move |size, _, _| {
                queried_size.set(Some(size));
                div().size_full().debug_selector(|| "contents".into())
            })
            .size(px(50.))
            .border_2()
            .px(px(4.))
            .pt(px(10.))
        });
        assert_eq!(
            cx.debug_bounds("contents"),
            Some(Bounds::new(point(px(6.), px(12.)), size(px(38.), px(36.))))
        );
        assert_eq!(queried_size.get(), Some(size(px(38.), px(36.))));
    }

    #[gpui::test]
    fn query_content_bounds_match_div_across_the_pixel_origin(cx: &mut TestAppContext) {
        fn place<E: Styled>(element: E) -> E {
            element
                .flex()
                .size(px(50.))
                .relative()
                .left(relative(-3. / 256.))
                .border(rems(0.125))
                .p(relative(1. / 128.))
        }

        let cx = cx.add_empty_window();
        for (scale_factor, content_width) in [(1., 44.), (1.25, 56.)] {
            cx.update(|window, _| {
                window.set_rem_size(px(16.));
                window.set_scale_factor(scale_factor);
            });
            let origin = point(px(0.), px(0.));
            let viewport = size(px(128. / scale_factor), px(128. / scale_factor));
            cx.draw(origin, viewport, |_, _| {
                div().flex().size_full().child(
                    place(div()).child(div().size_full().debug_selector(|| "div content".into())),
                )
            });

            let expected = cx
                .debug_bounds("div content")
                .expect("expected div content");
            assert_eq!(
                expected,
                Bounds::new(point(1., 3.), size(content_width, content_width))
                    .map(|value| px(value / scale_factor)),
                "scale factor {scale_factor}",
            );

            let queried_size = Rc::new(Cell::new(None));
            cx.draw(origin, viewport, |_, _| {
                let queried_size = queried_size.clone();
                div()
                    .flex()
                    .size_full()
                    .child(place(container_query(move |size, _, _| {
                        queried_size.set(Some(size));
                        div().size_full().debug_selector(|| "query content".into())
                    })))
            });
            assert_eq!(
                queried_size.get(),
                Some(expected.size),
                "scale factor {scale_factor}"
            );
            assert_eq!(
                cx.debug_bounds("query content"),
                Some(expected),
                "scale factor {scale_factor}",
            );
        }
    }

    #[gpui::test]
    fn query_contents_stay_inside_the_painted_border(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window, _| {
            window.set_rem_size(px(16.));
            window.set_scale_factor(1.);
        });
        for (padding, expected_x, expected_width) in [
            (px(0.).into(), 11., 45.),
            (px(-0.25).into(), 11., 45.),
            (rems(-1. / 64.).into(), 11., 45.),
            (relative(-1. / 512.), 10., 46.),
        ] {
            for clip_contents in [false, true] {
                let queried_size = Rc::new(Cell::new(None));
                cx.draw(point(px(10.), px(0.)), size(px(128.), px(128.)), |_, _| {
                    let queried_size = queried_size.clone();
                    div().flex().size_full().child(
                        container_query(move |size, _, _| {
                            queried_size.set(Some(size));
                            div().w(px(1.)).h_full().bg(black())
                        })
                        .size(px(50.))
                        .relative()
                        .left(relative(-3. / 256.))
                        .border_2()
                        .pl(padding)
                        .border_color(red())
                        .when(clip_contents, Styled::overflow_hidden),
                    )
                });

                cx.update(|window, _| {
                    let quads = &window.rendered_frame.scene.quads;
                    let marker = quads.iter().find(|quad| quad.background == black().into());
                    let left_border = quads
                        .iter()
                        .find(|quad| {
                            let strip = quad.content_mask.bounds;
                            quad.background == red().into()
                                && strip.origin.x == ScaledPixels(9.)
                                && strip.size.width == ScaledPixels(2.)
                        })
                        .expect("expected the left border");
                    let expected_x = ScaledPixels(expected_x);
                    let visible =
                        !clip_contents || expected_x >= left_border.content_mask.bounds.right();
                    assert_eq!(
                        marker.map(|quad| quad.bounds.origin.x),
                        visible.then_some(expected_x),
                        "padding {padding:?}, overflow hidden: {clip_contents}",
                    );
                    if let Some(marker) = marker.filter(|_| clip_contents) {
                        assert!(marker.content_mask.bounds.contains(&marker.bounds.origin));
                    }
                });
                assert_eq!(queried_size.get(), Some(size(px(expected_width), px(46.))));
            }
        }
    }

    #[gpui::test]
    fn query_preserves_intentional_negative_padding(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window, _| window.set_scale_factor(1.));
        for (offset, border_on_padding_side) in [(10., false), (-10., true)] {
            let queried_size = Rc::new(Cell::new(None));
            cx.draw(
                point(px(offset), px(offset - 10.)),
                size(px(128.), px(128.)),
                |_, _| {
                    let queried_size = queried_size.clone();
                    container_query(move |size, _, _| {
                        queried_size.set(Some(size));
                        div().size_full().debug_selector(|| "query content".into())
                    })
                    .size(px(50.))
                    .pl(px(-3.))
                    .pb(px(-4.))
                    .border_t(px(2.))
                    .when(border_on_padding_side, |query| {
                        query.border_l(px(2.)).border_b(px(2.))
                    })
                    .border_color(red())
                },
            );

            let (left_border, bottom_border) = if border_on_padding_side {
                (2., 2.)
            } else {
                (0., 0.)
            };
            let expected = Bounds::new(
                point(px(offset + left_border - 3.), px(offset - 8.)),
                size(px(53. - left_border), px(52. - bottom_border)),
            );
            assert_eq!(cx.debug_bounds("query content"), Some(expected));
            assert_eq!(queried_size.get(), Some(expected.size));
        }
    }

    #[gpui::test]
    fn hidden_and_invisible_queries_paint_nothing(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let cases: [(fn(ContainerQuery) -> ContainerQuery, usize, usize); 3] = [
            (|query| query, 1, 1),
            (Styled::hidden, 0, 0),
            (Styled::invisible, 1, 0),
        ];
        for (case, (style, expected_renders, expected_paints)) in cases.into_iter().enumerate() {
            let renders = Rc::new(Cell::new(0));
            let paints = Rc::new(Cell::new(0));
            cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
                let renders = renders.clone();
                let paints = paints.clone();
                style(container_query(move |_, _, _| {
                    renders.set(renders.get() + 1);
                    canvas(|_, _, _| {}, move |_, _, _, _| paints.set(paints.get() + 1))
                }))
            });
            assert_eq!(
                (renders.get(), paints.get()),
                (expected_renders, expected_paints),
                "case {case}"
            );
        }
    }
}
