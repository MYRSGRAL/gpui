use crate::{
    AnyElement, App, Bounds, Display, Element, ElementId, GlobalElementId, ImageCacheProvider,
    InspectorElementId, LayoutId, ParentElement, Pixels, Style, StyleRefinement, Styled,
    Visibility, Window,
};
use refineable::Refineable;
use smallvec::SmallVec;

/// An image cache element, all its child img elements will use the cache specified by this element.
/// Note that this could as simple as passing an `Entity<T: ImageCache>`
pub fn image_cache(image_cache_provider: impl ImageCacheProvider) -> ImageCacheElement {
    ImageCacheElement {
        image_cache_provider: Box::new(image_cache_provider),
        style: StyleRefinement::default(),
        children: SmallVec::default(),
    }
}

/// An image cache element.
pub struct ImageCacheElement {
    image_cache_provider: Box<dyn ImageCacheProvider>,
    style: StyleRefinement,
    children: SmallVec<[AnyElement; 2]>,
}

impl ParentElement for ImageCacheElement {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements)
    }
}

impl Styled for ImageCacheElement {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl Element for ImageCacheElement {
    type RequestLayoutState = SmallVec<[LayoutId; 4]>;
    type PrepaintState = ();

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
        let image_cache = self.image_cache_provider.provide(window, cx);
        window.with_image_cache(Some(image_cache), |window| {
            let mut style = Style::default();
            style.refine(&self.style);
            window.with_text_style(style.text_style().cloned(), |window| {
                let child_layout_ids = self
                    .children
                    .iter_mut()
                    .map(|child| child.request_layout(window, cx))
                    .collect::<SmallVec<_>>();
                let layout_id = window.request_layout(style, child_layout_ids.iter().copied(), cx);
                (layout_id, child_layout_ids)
            })
        })
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let mut style = Style::default();
        style.refine(&self.style);
        if style.display == Display::None {
            return;
        }

        let image_cache = self.image_cache_provider.provide(window, cx);
        let clip = window.overflow_clip(bounds, &style);
        window.with_image_cache(Some(image_cache), |window| {
            window.with_element_opacity(style.opacity, |window| {
                window.with_text_style(style.text_style().cloned(), |window| {
                    window.with_content_clip(clip, |window| {
                        for child in &mut self.children {
                            child.prepaint(window, cx);
                        }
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
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let mut style = Style::default();
        style.refine(&self.style);
        if style.display == Display::None || style.visibility == Visibility::Hidden {
            return;
        }

        let image_cache = self.image_cache_provider.provide(window, cx);
        window.with_image_cache(Some(image_cache), |window| {
            window.with_element_opacity(style.opacity, |window| {
                style.paint(bounds, window, cx, |window, cx| {
                    let clip = window.overflow_clip(bounds, &style);
                    window.with_text_style(style.text_style().cloned(), |window| {
                        window.with_content_clip(clip, |window| {
                            for child in &mut self.children {
                                child.paint(window, cx);
                            }
                        })
                    })
                });
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::ImageCacheElement;
    use crate::{
        Bounds, Context, Entity, ImageSource, IntoElement, ListAlignment, ListState, Render,
        RetainAllImageCache, ScaledPixels, TestAppContext, Window, black, canvas, div, image_cache,
        img, list, point, prelude::*, px, red, size, uniform_list,
    };
    use http_client::FakeHttpClient;
    use std::{cell::Cell, rc::Rc};

    #[gpui::test]
    fn styles_apply_to_the_element_and_its_children(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let cache = cx.update(|_, cx| RetainAllImageCache::new(cx));
        let child = Rc::new(Cell::new(None));
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
            let child = child.clone();
            image_cache(cache.clone())
                .size(px(50.))
                .bg(black())
                .text_color(red())
                .line_height(px(40.))
                .opacity(0.5)
                .overflow_hidden()
                // One line of text, which puts the canvas below it.
                .child("text")
                .child(canvas(
                    |_, _, _| {},
                    move |bounds, _, window, _| {
                        child.set(Some((
                            bounds.origin.y,
                            window.text_style().color,
                            window.element_opacity(),
                            window.content_mask().bounds.size,
                        )));
                    },
                ))
        });
        assert_eq!(
            child.get(),
            Some((px(40.), red(), 0.5, size(px(50.), px(50.))))
        );
        cx.update(|window, _| {
            let [background] = window.rendered_frame.scene.quads.as_slice() else {
                panic!("expected only the background");
            };
            assert_eq!(background.background, black().opacity(0.5).into());
        });
    }

    #[gpui::test]
    fn children_are_clipped_inside_a_border_rounded_to_device_pixels(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let cache = cx.update(|_, cx| RetainAllImageCache::new(cx));
        cx.update(|window, _| window.set_scale_factor(1.75));
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
            image_cache(cache)
                .size(px(100.))
                .border_1()
                .border_color(red())
                .overflow_hidden()
                .child(
                    div()
                        .absolute()
                        .top(px(-10.))
                        .left(px(-10.))
                        .size(px(200.))
                        .bg(black()),
                )
        });
        cx.update(|window, _| {
            let mut quads = window.rendered_frame.scene.quads.iter();
            let child = quads
                .find(|quad| quad.background == black().into())
                .expect("the child should be painted");
            // The border is 1.75 device pixels wide, painted as 2.
            assert_eq!(
                child.content_mask.bounds,
                Bounds::new(point(2., 2.), size(171., 171.)).map(ScaledPixels)
            );
        });
    }

    #[gpui::test]
    fn hidden_and_invisible_elements_paint_nothing(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let cache = cx.update(|_, cx| RetainAllImageCache::new(cx));
        type Restyle = fn(ImageCacheElement) -> ImageCacheElement;
        let cases: [(Restyle, usize, usize); 3] = [
            (|element| element, 1, 1),
            (Styled::hidden, 0, 0),
            (Styled::invisible, 1, 0),
        ];
        for (case, (restyle, expected_prepaints, expected_paints)) in cases.into_iter().enumerate()
        {
            let prepaints = Rc::new(Cell::new(0));
            let paints = Rc::new(Cell::new(0));
            cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
                let prepaints = prepaints.clone();
                let paints = paints.clone();
                restyle(image_cache(cache.clone()).size(px(50.)).bg(black())).child(canvas(
                    move |_, _, _| prepaints.set(prepaints.get() + 1),
                    move |_, _, _, _| paints.set(paints.get() + 1),
                ))
            });
            assert_eq!(
                (prepaints.get(), paints.get()),
                (expected_prepaints, expected_paints),
                "case {case}"
            );
            cx.update(|window, _| {
                assert_eq!(
                    window.rendered_frame.scene.quads.len(),
                    expected_paints,
                    "case {case}"
                );
            });
        }
    }

    #[gpui::test]
    fn rows_laid_out_in_prepaint_use_the_image_cache(cx: &mut TestAppContext) {
        const UNIFORM_LIST_IMAGE: &str = "https://example.com/uniform-list.png";
        const LIST_IMAGE: &str = "https://example.com/list.png";

        struct Rows {
            cache: Entity<RetainAllImageCache>,
            list: ListState,
        }

        impl Render for Rows {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                image_cache(self.cache.clone())
                    .size_full()
                    .child(
                        uniform_list("uniform-list", 1, |_, _, _| {
                            vec![img(UNIFORM_LIST_IMAGE).size(px(20.))]
                        })
                        .h(px(20.)),
                    )
                    .child(
                        list(self.list.clone(), |_, _, _| {
                            img(LIST_IMAGE).size(px(20.)).into_any_element()
                        })
                        .h(px(20.)),
                    )
            }
        }

        cx.update(|cx| {
            cx.set_http_client(FakeHttpClient::create(|_| std::future::pending()));
        });
        let cache = cx.update(RetainAllImageCache::new);
        let (_, cx) = cx.add_window_view({
            let cache = cache.clone();
            move |_, _| Rows {
                cache,
                list: ListState::new(1, ListAlignment::Top, px(0.)),
            }
        });
        cx.run_until_parked();

        cache.read_with(cx, |cache, _| assert_eq!(cache.len(), 2));
        cx.update(|_, cx| {
            assert!(!ImageSource::from(UNIFORM_LIST_IMAGE).is_asset_cached(cx));
            assert!(!ImageSource::from(LIST_IMAGE).is_asset_cached(cx));
        });
    }
}
