use crate::{
    AnyElement, App, Bounds, Element, GlobalElementId, InspectorElementId, IntoElement, LayoutId,
    Pixels, Window,
};

/// Builds a `Deferred` element, which delays the layout and paint of its child.
pub fn deferred(child: impl IntoElement) -> Deferred {
    Deferred {
        child: Some(child.into_any_element()),
        priority: 0,
    }
}

/// An element which delays the painting of its child until after all of
/// its ancestors, while keeping its layout as part of the current element tree.
pub struct Deferred {
    child: Option<AnyElement>,
    priority: usize,
}

impl Deferred {
    /// Sets the `priority` value of the `deferred` element, which
    /// determines the drawing order relative to other deferred elements,
    /// with higher values being drawn on top.
    pub fn with_priority(mut self, priority: usize) -> Self {
        self.priority = priority;
        self
    }
}

impl Element for Deferred {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<crate::ElementId> {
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
    ) -> (LayoutId, ()) {
        let layout_id = self.child.as_mut().unwrap().request_layout(window, cx);
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        _cx: &mut App,
    ) {
        let child = self.child.take().unwrap();
        let element_offset = window.element_offset();
        window.defer_draw(child, element_offset, self.priority, None)
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        _window: &mut Window,
        _cx: &mut App,
    ) {
    }
}

impl Deferred {
    /// Sets a priority for the element. A higher priority conceptually means painting the element
    /// on top of deferred draws with a lower priority (i.e. closer to the viewer).
    pub fn priority(mut self, priority: usize) -> Self {
        self.priority = priority;
        self
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, rc::Rc};

    use crate::{
        AvailableSpace, Bounds, ContentMask, Context, Entity, ExternalPaths, FileDropEvent,
        Modifiers, MouseButton, StyleRefinement, TestAppContext, Window, anchored, canvas,
        container_query, deferred, div, point, prelude::*, px, size,
    };
    use crate::{ImageSource, RetainAllImageCache, img};
    use http_client::FakeHttpClient;

    struct SubscriptionLeaf {
        value: usize,
        output: Rc<Cell<usize>>,
    }

    struct SubscriptionPanel {
        leaf: Entity<SubscriptionLeaf>,
        deferred_child: bool,
        renders: Rc<Cell<usize>>,
    }

    impl Render for SubscriptionPanel {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.renders.set(self.renders.get() + 1);
            let leaf = self.leaf.clone();
            let child = crate::canvas(
                |_, _, _| {},
                move |_, _, _, cx| {
                    let leaf = leaf.read(cx);
                    leaf.output.set(leaf.value);
                },
            )
            .size(px(50.));
            if self.deferred_child {
                deferred(child).into_any_element()
            } else {
                child.into_any_element()
            }
        }
    }

    struct SubscriptionRoot {
        panel: Entity<SubscriptionPanel>,
        deferred_panel: bool,
        renders: Rc<Cell<usize>>,
    }

    impl Render for SubscriptionRoot {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.renders.set(self.renders.get() + 1);
            let panel = self
                .panel
                .clone()
                .cached(StyleRefinement::default().size(px(100.)));
            if self.deferred_panel {
                deferred(panel).into_any_element()
            } else {
                panel.into_any_element()
            }
        }
    }

    #[gpui::test]
    fn deferred_images_load_through_the_ancestor_image_cache(cx: &mut TestAppContext) {
        const IMAGE_URI: &str = "https://example.com/image.png";

        struct DeferredImage(Entity<RetainAllImageCache>);

        impl Render for DeferredImage {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .image_cache(self.0.clone())
                    .child(deferred(img(IMAGE_URI).size(px(20.))))
            }
        }

        cx.update(|cx| {
            cx.set_http_client(FakeHttpClient::create(|_| std::future::pending()));
        });
        let cache = cx.update(RetainAllImageCache::new);
        let (_, cx) = cx.add_window_view({
            let cache = cache.clone();
            move |_, _| DeferredImage(cache)
        });
        cx.run_until_parked();

        cache.read_with(cx, |cache, _| assert_eq!(cache.len(), 1));
        cx.update(|_, cx| assert!(!ImageSource::from(IMAGE_URI).is_asset_cached(cx)));
    }

    #[gpui::test]
    fn test_cached_reuse_keeps_entity_subscriptions(cx: &mut TestAppContext) {
        for deferred_child in [true, false] {
            for deferred_panel in [false, true] {
                let output = Rc::new(Cell::new(0));
                let renders = Rc::new(Cell::new(0));
                let root_renders = Rc::new(Cell::new(0));
                let leaf = cx.new(|_| SubscriptionLeaf {
                    value: 1,
                    output: output.clone(),
                });
                let panel = cx.new(|_| SubscriptionPanel {
                    leaf: leaf.clone(),
                    deferred_child,
                    renders: renders.clone(),
                });
                let window = cx.open_window(size(px(800.), px(600.)), |_, _| SubscriptionRoot {
                    panel,
                    deferred_panel,
                    renders: root_renders.clone(),
                });
                cx.run_until_parked();
                assert_eq!(output.get(), 1);
                let initial_renders = renders.get();
                for _ in 0..2 {
                    window
                        .update(cx, |_, _, cx| cx.notify())
                        .expect("notify root");
                    cx.run_until_parked();
                    assert_eq!(
                        renders.get(),
                        initial_renders,
                        "panel should reuse its cache"
                    );
                }

                let renders_before_notify = root_renders.get();
                leaf.update(cx, |leaf, cx| {
                    leaf.value = 2;
                    cx.notify();
                });
                cx.run_until_parked();
                let context =
                    format!("deferred child {deferred_child}, deferred panel {deferred_panel}");
                assert!(
                    root_renders.get() > renders_before_notify,
                    "leaf notification should redraw: {context}"
                );
                // A plain entity read has no dispatch-tree path to invalidate the
                // cached panel, so refresh to run the paint callback again.
                window
                    .update(cx, |_, window, _| window.refresh())
                    .expect("refresh canvas");
                cx.run_until_parked();
                assert_eq!(output.get(), 2, "{context}");
            }
        }
    }

    /// A stand-in for a dock panel hosting a popover (deferred draw) whose
    /// content opens another popover (a deferred draw created while
    /// prepainting the first one's content).
    struct PanelView;

    impl Render for PanelView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().key_context("Panel").size_full().child(
                deferred(
                    anchored().position(point(px(10.), px(10.))).child(
                        div().key_context("Popover").w(px(200.)).h(px(200.)).child(
                            deferred(
                                anchored().position(point(px(30.), px(30.))).child(
                                    div()
                                        .key_context("NestedMenu")
                                        .debug_selector(|| "NESTED_MENU".into())
                                        .w(px(50.))
                                        .h(px(50.)),
                                ),
                            )
                            .with_priority(2),
                        ),
                    ),
                )
                .with_priority(1),
            )
        }
    }

    struct RootView {
        panel: Entity<PanelView>,
    }

    impl Render for RootView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().key_context("Root").size_full().child(
                self.panel
                    .clone()
                    .cached(StyleRefinement::default().size_full()),
            )
        }
    }

    /// Regression test for a crash with nested deferred draws (e.g. a popover
    /// menu inside a popover hosted by a cached dock panel). Prepaint indices
    /// recorded during the deferred draw rounds must index the same
    /// `deferred_draws` vector that `reuse_prepaint` slices on the next frame;
    /// previously they were measured against a transient per-round vector, so
    /// reusing the panel's subtree grafted the wrong deferred draws and
    /// panicked in the dispatch tree.
    #[gpui::test]
    fn test_nested_deferred_draws_with_reused_views(cx: &mut TestAppContext) {
        let window = cx.open_window(size(px(800.), px(600.)), |_, cx| {
            let panel = cx.new(|_| PanelView);
            RootView { panel }
        });
        cx.run_until_parked();

        let menu_bounds = window
            .update(cx, |_, window, _| {
                window
                    .rendered_frame
                    .debug_bounds
                    .get("NESTED_MENU")
                    .copied()
            })
            .unwrap()
            .expect("NESTED_MENU debug bounds not found");
        assert_eq!(menu_bounds.size, size(px(50.), px(50.)));

        // Re-render only the root view; the panel is cached, so its subtree -
        // including both deferred draw records - is reused from the previous
        // frame.
        window.update(cx, |_, _, cx| cx.notify()).unwrap();
        cx.run_until_parked();

        // Reuse the subtree a second time, exercising ranges that were
        // themselves recorded during a reused frame.
        window.update(cx, |_, _, cx| cx.notify()).unwrap();
        cx.run_until_parked();

        // Re-render the panel itself again to prove the popovers still draw.
        window
            .update(cx, |root, _, cx| {
                root.panel.update(cx, |_, cx| cx.notify());
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |_, window, _| {
                assert_eq!(window.rendered_frame.deferred_draws.len(), 2);
                assert!(
                    window
                        .rendered_frame
                        .debug_bounds
                        .contains_key("NESTED_MENU")
                );
            })
            .unwrap();
    }

    struct MaskedOverlayView(Rc<Cell<usize>>);

    impl Render for MaskedOverlayView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let clicks = self.0.clone();
            let on_click = move |_: &_, _: &mut _, _: &mut _| clicks.set(clicks.get() + 1);
            let overlay = |bounds: Bounds<_>, window: &mut Window, cx: &mut _| {
                let mut overlay = div().size(px(200.)).occlude().into_any_element();
                overlay.layout_as_root(AvailableSpace::min_size(), window, cx);
                let mask = ContentMask {
                    bounds: Bounds::new(bounds.origin, size(px(100.), px(200.))),
                };
                window.defer_draw(overlay, bounds.origin, 1, Some(mask));
            };
            div()
                .size_full()
                .child(
                    div()
                        .absolute()
                        .size(px(200.))
                        .on_mouse_down(MouseButton::Left, on_click),
                )
                .child(canvas(overlay, |_, _, _, _| {}).size_full())
        }
    }

    #[gpui::test]
    fn test_deferred_content_mask_clips_hitboxes(cx: &mut TestAppContext) {
        let clicks = Rc::new(Cell::new(0));
        let (_, cx) = cx.add_window_view({
            let clicks = clicks.clone();
            |_, _| MaskedOverlayView(clicks)
        });
        cx.run_until_parked();

        cx.simulate_click(point(px(50.), px(50.)), Modifiers::none());
        assert_eq!(clicks.get(), 0, "the visible overlay should block clicks");

        cx.simulate_click(point(px(150.), px(50.)), Modifiers::none());
        assert_eq!(clicks.get(), 1, "the clipped area should not block clicks");
    }

    fn painted_colors_at(window: &Window, target: crate::Point<crate::Pixels>) -> Vec<crate::Hsla> {
        let p = target.scale(window.scale_factor());
        window
            .painted_quads()
            .iter()
            .filter(|q| q.bounds.intersect(&q.content_mask.bounds).contains(&p))
            .filter_map(|q| q.background.as_solid())
            .collect()
    }

    #[gpui::test]
    fn deferred_children_inherit_opacity_without_affecting_siblings(cx: &mut TestAppContext) {
        struct View;

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let overlay = |color| deferred(div().size_full().bg(color));
                let nested = deferred(div().size_full().opacity(0.5).child(overlay(crate::red())));
                div()
                    .size_full()
                    .child(div().absolute().inset_0().opacity(0.5).child(nested))
                    .child(
                        div()
                            .absolute()
                            .inset_0()
                            .opacity(0.)
                            .child(overlay(crate::blue())),
                    )
                    .child(overlay(crate::green().opacity(0.5)).with_priority(1))
            }
        }

        let (_, cx) = cx.add_window_view(|_, _| View);
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert_eq!(
                painted_colors_at(window, point(px(10.), px(10.))),
                [crate::red().opacity(0.25), crate::green().opacity(0.5)]
            );
        });
    }

    #[gpui::test]
    fn nested_deferred_children_inherit_drag_over_opacity(cx: &mut TestAppContext) {
        struct Panel {
            renders: Rc<Cell<usize>>,
            opacity: f32,
        }

        impl Render for Panel {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.renders.set(self.renders.get() + 1);
                div().size_full().child(
                    div()
                        .absolute()
                        .left(px(100.))
                        .size(px(80.))
                        .opacity(self.opacity)
                        .drag_over::<u32>(|style, _, _, _| style.opacity(0.25))
                        .child(div().absolute().inset_0().bg(crate::green()))
                        .child(
                            deferred(
                                div()
                                    .absolute()
                                    .inset_0()
                                    .opacity(0.5)
                                    .child(deferred(div().absolute().inset_0().bg(crate::red()))),
                            )
                            .with_priority(1),
                        )
                        .child(
                            canvas(
                                |bounds, window, cx| {
                                    let mut overlay = div()
                                        .w(bounds.size.width)
                                        .h(bounds.size.height)
                                        .bg(crate::blue())
                                        .into_any_element();
                                    overlay.layout_as_root(AvailableSpace::min_size(), window, cx);
                                    window.defer_draw(overlay, bounds.origin, 2, None);
                                },
                                |_, _, _, _| {},
                            )
                            .absolute()
                            .inset_0(),
                        ),
                )
            }
        }

        struct Root {
            panel: Entity<Panel>,
            occludes: bool,
        }

        impl Render for Root {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .child(
                        div()
                            .id("drag-source")
                            .size(px(50.))
                            .on_drag(7_u32, |_, _, _, cx| cx.new(|_| crate::Empty)),
                    )
                    .child(
                        self.panel
                            .clone()
                            .cached(StyleRefinement::default().absolute().inset_0()),
                    )
                    .when(self.occludes, |root| {
                        root.child(deferred(div().absolute().inset_0().occlude()).with_priority(3))
                    })
            }
        }

        let renders = Rc::new(Cell::new(0));
        let (root, cx) = cx.add_window_view(|_, cx| Root {
            panel: cx.new(|_| Panel {
                renders: renders.clone(),
                opacity: 1.0,
            }),
            occludes: false,
        });
        let target = point(px(120.), px(20.));
        let colors = |cx: &mut crate::VisualTestContext| {
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                painted_colors_at(window, target)
            })
        };
        let colors_without_drag = [crate::green(), crate::red().opacity(0.5), crate::blue()];
        let colors_with_drag = [
            crate::green().opacity(0.25),
            crate::red().opacity(0.125),
            crate::blue().opacity(0.25),
        ];
        assert_eq!(colors(cx), colors_without_drag);

        cx.simulate_mouse_down(
            point(px(10.), px(10.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        cx.simulate_mouse_move(target, MouseButton::Left, Modifiers::none());
        assert!(cx.update(|_, cx| cx.has_active_drag()));

        let mut drag_frames = vec![colors(cx)];
        let renders_after_drag = renders.get();
        for _ in 0..2 {
            root.update(cx, |_, cx| cx.notify());
            drag_frames.push(colors(cx));
        }
        assert_eq!(
            renders.get(),
            renders_after_drag,
            "panel should reuse its cache"
        );

        assert_eq!(drag_frames, [colors_with_drag; 3]);

        let panel_notifications = Rc::new(Cell::new(0));
        let _observation = root.update(cx, |root, cx| {
            let panel_notifications = panel_notifications.clone();
            cx.observe(&root.panel, move |_, _, _| {
                panel_notifications.set(panel_notifications.get() + 1);
            })
        });
        for (occludes, expected) in [(true, colors_without_drag), (false, colors_with_drag)] {
            let before = renders.get();
            root.update(cx, |root, cx| {
                root.occludes = occludes;
                cx.notify();
            });
            colors(cx);
            assert_eq!(renders.get(), before);

            let callbacks = cx.update(|window, cx| window.simulate_next_frame(cx));
            assert_eq!(colors(cx), expected);
            assert_eq!(callbacks, 1);
            assert_eq!(renders.get(), before + 1);

            root.update(cx, |_, cx| cx.notify());
            assert_eq!(colors(cx), expected);
            assert_eq!(renders.get(), before + 1);
            assert_eq!(cx.update(|window, cx| window.simulate_next_frame(cx)), 0);
        }
        assert_eq!(panel_notifications.get(), 0);

        root.update(cx, |root, cx| {
            root.panel.update(cx, |panel, cx| {
                panel.opacity = 0.0;
                cx.notify();
            });
        });
        assert_eq!(panel_notifications.get(), 1);
        cx.simulate_mouse_move(target, MouseButton::Left, Modifiers::none());
        assert_eq!(colors(cx), colors_with_drag);

        cx.simulate_mouse_up(target, MouseButton::Left, Modifiers::none());
        assert!(colors(cx).is_empty());
    }

    #[gpui::test]
    fn deferred_drag_opacity_matches_cached_and_fresh_paint(cx: &mut TestAppContext) {
        struct Panel(Rc<Cell<usize>>);

        impl Render for Panel {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.0.set(self.0.get() + 1);
                div()
                    .size_full()
                    .bg(crate::green())
                    .child(deferred(div().absolute().inset_0().bg(crate::red())).with_priority(1))
            }
        }

        struct Root {
            panel: Entity<Panel>,
            changed: bool,
        }

        impl Render for Root {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let (outer_opacity, inner_opacity) = if self.changed {
                    (1.0, 0.25)
                } else {
                    (0.5, 0.5)
                };
                div()
                    .size_full()
                    .child(
                        div()
                            .id("drag-source")
                            .size(px(50.))
                            .on_drag(7_u32, |_, _, _, cx| cx.new(|_| crate::Empty)),
                    )
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left(px(100.))
                            .size(px(80.))
                            .opacity(0.25)
                            .drag_over::<u32>(move |style, _, _, _| style.opacity(outer_opacity))
                            .child(
                                deferred(
                                    div()
                                        .absolute()
                                        .inset_0()
                                        .drag_over::<u32>(move |style, _, _, _| {
                                            style.opacity(inner_opacity)
                                        })
                                        .child(
                                            self.panel
                                                .clone()
                                                .cached(StyleRefinement::default().size_full()),
                                        ),
                                )
                                .with_priority(20),
                            ),
                    )
            }
        }

        let renders = Rc::new(Cell::new(0));
        let (root, cx) = cx.add_window_view(|_, cx| Root {
            panel: cx.new(|_| Panel(renders.clone())),
            changed: false,
        });
        let target = point(px(120.), px(20.));
        let colors = |cx: &mut crate::VisualTestContext| {
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                painted_colors_at(window, target)
            })
        };
        let expected = [crate::red().opacity(0.25), crate::green().opacity(0.25)];
        assert_eq!(colors(cx), expected);

        let before_drag = renders.get();
        cx.simulate_mouse_down(
            point(px(10.), px(10.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        cx.simulate_mouse_move(target, MouseButton::Left, Modifiers::none());
        assert!(cx.update(|_, cx| cx.has_active_drag()));
        let initial = colors(cx);
        let during_drag = renders.get();
        assert!(during_drag > before_drag);

        root.update(cx, |root, cx| {
            root.changed = true;
            cx.notify();
        });
        let replayed = colors(cx);
        assert_eq!(renders.get(), during_drag);

        root.update(cx, |root, cx| root.panel.update(cx, |_, cx| cx.notify()));
        let fresh = colors(cx);
        let before_release = renders.get();
        assert!(before_release > during_drag);

        cx.simulate_mouse_up(target, MouseButton::Left, Modifiers::none());
        assert_eq!(colors(cx), expected);
        assert!(renders.get() > before_release);
        assert_eq!(replayed, fresh);
        assert_eq!([initial, fresh], [expected; 2]);
    }

    #[gpui::test]
    fn deferred_children_of_an_invisible_element_are_not_drawn(cx: &mut TestAppContext) {
        struct CachedPopup;

        impl Render for CachedPopup {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                deferred(div().size(px(20.)).occlude().bg(crate::red()))
            }
        }

        struct Panel {
            visible: bool,
            popup: Entity<CachedPopup>,
            clicks: Rc<Cell<usize>>,
        }

        impl Render for Panel {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let clicks = self.clicks.clone();
                let popup = |color| deferred(div().size(px(20.)).occlude().bg(color));
                let content = |panel: crate::Div| {
                    panel
                        .child(popup(crate::red()))
                        .child(container_query(move |_, _, _| popup(crate::red())).size(px(20.)))
                        .child(
                            self.popup
                                .clone()
                                .cached(StyleRefinement::default().size(px(20.))),
                        )
                };
                div()
                    .size_full()
                    .on_mouse_down(MouseButton::Left, move |_, _, _| {
                        clicks.set(clicks.get() + 1)
                    })
                    .child(content(div()).when(!self.visible, |panel| panel.invisible()))
                    .child(
                        container_query(move |_, _, _| popup(crate::red()))
                            .size(px(20.))
                            .when(!self.visible, |panel| panel.invisible()),
                    )
                    .child(
                        div().group("row").size(px(20.)).child(
                            div()
                                .invisible()
                                .group_hover("row", |style| style.visible())
                                .child(popup(crate::blue())),
                        ),
                    )
            }
        }

        let clicks = Rc::new(Cell::new(0));
        let (panel, cx) = cx.add_window_view({
            let clicks = clicks.clone();
            |_, cx| Panel {
                visible: false,
                popup: cx.new(|_| CachedPopup),
                clicks,
            }
        });
        let popups = [10., 30., 50., 70.].map(|y| point(px(10.), px(y)));
        // A hidden toolbar that the pointer can show keeps the menu it opened.
        let hover_popup = point(px(10.), px(90.));

        for visible in [false, true, false, true] {
            panel.update(cx, |panel, cx| {
                panel.visible = visible;
                cx.notify();
            });
            cx.run_until_parked();
            for popup in popups {
                let expected = if visible {
                    vec![crate::red()]
                } else {
                    Vec::new()
                };
                cx.update(|window, _| assert_eq!(painted_colors_at(window, popup), expected));
                clicks.set(0);
                cx.simulate_click(popup, Modifiers::none());
                assert_eq!(clicks.get(), usize::from(!visible), "click at {popup:?}");
            }
            cx.update(|window, _| {
                assert_eq!(painted_colors_at(window, hover_popup), [crate::blue()])
            });
        }
    }

    #[gpui::test]
    fn test_nested_deferred_hit_order_respects_priority(cx: &mut TestAppContext) {
        struct View {
            clicks: Rc<Cell<usize>>,
            parent_priority: usize,
            target_priority: usize,
            backdrop_priority: Option<usize>,
            occlude_parent: bool,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let clicks = self.clicks.clone();
                let popup = deferred(
                    div()
                        .size(px(80.))
                        .bg(crate::red())
                        .on_mouse_down(MouseButton::Left, move |_, _, _| {
                            clicks.set(clicks.get() + 1)
                        }),
                )
                .with_priority(self.target_priority);
                let mut parent = div().child(popup);
                if self.occlude_parent {
                    parent = parent.size(px(160.)).bg(crate::blue()).occlude();
                }
                let mut root = div()
                    .size_full()
                    .child(deferred(parent).with_priority(self.parent_priority));
                if let Some(priority) = self.backdrop_priority {
                    root = root.child(
                        deferred(div().absolute().inset_0().bg(crate::blue()).occlude())
                            .with_priority(priority),
                    );
                }
                root
            }
        }

        let cases = [
            (0, 1, Some(20), false, [crate::red(), crate::blue()], 0),
            (0, 30, Some(20), false, [crate::blue(), crate::red()], 1),
            (20, 1, None, true, [crate::red(), crate::blue()], 0),
        ];
        let target = point(px(40.), px(40.));
        for (
            parent_priority,
            target_priority,
            backdrop_priority,
            occlude_parent,
            colors,
            expected,
        ) in cases
        {
            let clicks = Rc::new(Cell::new(0));
            let (_, cx) = cx.add_window_view({
                let clicks = clicks.clone();
                move |_, _| View {
                    clicks,
                    parent_priority,
                    target_priority,
                    backdrop_priority,
                    occlude_parent,
                }
            });
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                assert_eq!(painted_colors_at(window, target), colors);
            });
            cx.simulate_click(target, Modifiers::none());
            assert_eq!(clicks.get(), expected);
        }
    }

    #[gpui::test]
    fn test_cached_view_nested_deferred_hit_order_across_frames(cx: &mut TestAppContext) {
        struct CachedPanel {
            clicks: Rc<Cell<usize>>,
            renders: Rc<Cell<usize>>,
        }

        impl Render for CachedPanel {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.renders.set(self.renders.get() + 1);
                let clicks = self.clicks.clone();
                let popup = deferred(
                    div()
                        .size(px(80.))
                        .bg(crate::red())
                        .on_mouse_down(MouseButton::Left, move |_, _, _| {
                            clicks.set(clicks.get() + 1)
                        }),
                )
                .with_priority(10);
                div().size_full().child(deferred(div().child(popup)))
            }
        }

        struct CachedRoot {
            panel: Entity<CachedPanel>,
            backdrop_priority: Option<usize>,
            extra_hitboxes: usize,
        }

        impl Render for CachedRoot {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let mut root = div().size_full();
                for _ in 0..self.extra_hitboxes {
                    root = root.child(
                        div()
                            .absolute()
                            .top(px(200.))
                            .left(px(200.))
                            .size(px(10.))
                            .occlude(),
                    );
                }
                root = root.child(
                    self.panel
                        .clone()
                        .cached(StyleRefinement::default().size_full()),
                );
                if let Some(priority) = self.backdrop_priority {
                    root = root.child(
                        deferred(div().absolute().inset_0().bg(crate::blue()).occlude())
                            .with_priority(priority),
                    );
                }
                root
            }
        }

        let clicks = Rc::new(Cell::new(0));
        let renders = Rc::new(Cell::new(0));
        let (root, cx) = cx.add_window_view({
            let clicks = clicks.clone();
            let renders = renders.clone();
            move |_, cx| {
                let panel = cx.new(|_| CachedPanel { clicks, renders });
                CachedRoot {
                    panel,
                    backdrop_priority: None,
                    extra_hitboxes: 0,
                }
            }
        });
        let target = point(px(40.), px(40.));
        let steps: &[(Option<usize>, usize, &[crate::Hsla], usize)] = &[
            (None, 0, &[crate::red()], 1),
            (Some(20), 2, &[crate::red(), crate::blue()], 1),
            (Some(10), 0, &[crate::blue(), crate::red()], 2),
            (Some(5), 3, &[crate::blue(), crate::red()], 3),
            (Some(20), 1, &[crate::red(), crate::blue()], 3),
            (None, 0, &[crate::red()], 4),
        ];
        for &(backdrop_priority, extra_hitboxes, colors, expected_clicks) in steps {
            root.update(cx, |root, cx| {
                root.backdrop_priority = backdrop_priority;
                root.extra_hitboxes = extra_hitboxes;
                cx.notify();
            });
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                assert_eq!(painted_colors_at(window, target), colors);
            });
            assert_eq!(renders.get(), 1, "panel should reuse its cache");
            cx.simulate_click(target, Modifiers::none());
            assert_eq!(clicks.get(), expected_clicks);
        }
    }

    #[gpui::test]
    fn test_nested_deferred_block_mouse_except_scroll_and_occlude_scroll(cx: &mut TestAppContext) {
        struct View {
            clicks: Rc<Cell<usize>>,
            scrolls: Rc<Cell<usize>>,
            block_scroll: bool,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let clicks = self.clicks.clone();
                let scrolls = self.scrolls.clone();
                let target = div()
                    .size(px(80.))
                    .on_mouse_down(MouseButton::Left, move |_, _, _| {
                        clicks.set(clicks.get() + 1)
                    })
                    .on_scroll(move |_, _, _| scrolls.set(scrolls.get() + 1));
                let overlay = if self.block_scroll {
                    div().absolute().inset_0().occlude()
                } else {
                    div().absolute().inset_0().block_mouse_except_scroll()
                };
                div()
                    .size_full()
                    .child(deferred(div().child(deferred(target).with_priority(1))))
                    .child(deferred(overlay).with_priority(20))
            }
        }

        let clicks = Rc::new(Cell::new(0));
        let scrolls = Rc::new(Cell::new(0));
        let (view, cx) = cx.add_window_view({
            let clicks = clicks.clone();
            let scrolls = scrolls.clone();
            move |_, _| View {
                clicks,
                scrolls,
                block_scroll: false,
            }
        });
        let target = point(px(40.), px(40.));
        cx.run_until_parked();

        cx.simulate_click(target, Modifiers::none());
        assert_eq!(clicks.get(), 0);
        let scroll_event = crate::ScrollEvent {
            position: target,
            delta: crate::ScrollDelta::Pixels(point(px(0.), px(-20.))),
            ..Default::default()
        };
        cx.simulate_event(scroll_event.clone());
        assert_eq!(scrolls.get(), 1);

        view.update(cx, |view, cx| {
            view.block_scroll = true;
            cx.notify();
        });
        cx.run_until_parked();
        cx.simulate_event(scroll_event);
        assert_eq!(scrolls.get(), 1);
    }

    fn group_styled_square() -> crate::Stateful<crate::Div> {
        div()
            .id("square")
            .size(px(20.))
            .bg(crate::red())
            .group_hover("row", |style| style.bg(crate::blue()))
            .group_active("row", |style| style.bg(crate::green()))
            .group_drag_over::<ExternalPaths>("row", |style| style.bg(crate::black()))
    }

    #[gpui::test]
    fn deferred_children_follow_an_ancestor_group(cx: &mut TestAppContext) {
        struct View;

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .group("row")
                    .size(px(100.))
                    .child(deferred(div().child(deferred(group_styled_square()))))
            }
        }

        let (_, cx) = cx.add_window_view(|_, _| View);
        let square = point(px(10.), px(10.));
        let row = point(px(50.), px(50.));
        let colors = |window: &mut Window, _: &mut crate::App| painted_colors_at(window, square);

        cx.simulate_mouse_move(row, None, Modifiers::none());
        assert_eq!(cx.update(colors), [crate::blue()]);

        cx.simulate_mouse_down(row, MouseButton::Left, Modifiers::none());
        assert_eq!(cx.update(colors), [crate::green()]);
        cx.simulate_mouse_up(row, MouseButton::Left, Modifiers::none());

        cx.simulate_mouse_move(point(px(200.), px(200.)), None, Modifiers::none());
        assert_eq!(cx.update(colors), [crate::red()]);

        cx.simulate_event(FileDropEvent::Entered {
            position: row,
            paths: ExternalPaths(Default::default()),
        });
        assert_eq!(cx.update(colors), [crate::black()]);
    }

    #[gpui::test]
    fn cached_deferred_content_follows_outer_group_changes(cx: &mut TestAppContext) {
        struct Panel {
            renders: Rc<Cell<usize>>,
            shadow: bool,
        }

        impl Render for Panel {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.renders.set(self.renders.get() + 1);
                div().size_full().child(deferred(
                    div()
                        .size(px(20.))
                        .when(self.shadow, |inner| inner.group("row"))
                        .child(deferred(group_styled_square())),
                ))
            }
        }

        struct Root {
            panel: Entity<Panel>,
            grouped: bool,
        }

        impl Render for Root {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size(px(100.))
                    .when(self.grouped, |root| root.group("row"))
                    .child(
                        self.panel
                            .clone()
                            .cached(StyleRefinement::default().size_full()),
                    )
            }
        }

        for shadow in [true, false] {
            let renders = Rc::new(Cell::new(0));
            let (root, cx) = cx.add_window_view(|_, cx| Root {
                panel: cx.new(|_| Panel {
                    renders: renders.clone(),
                    shadow,
                }),
                grouped: true,
            });
            cx.simulate_mouse_move(point(px(50.), px(50.)), None, Modifiers::none());
            for grouped in [true, false, false, true, true] {
                let before = renders.get();
                let changed = root.update(cx, |root, cx| {
                    let changed = root.grouped != grouped;
                    root.grouped = grouped;
                    cx.notify();
                    changed
                });
                cx.run_until_parked();
                let colors = cx.update(|window, cx| {
                    window.draw(cx).clear(cx);
                    painted_colors_at(window, point(px(10.), px(10.)))
                });
                let expected = if grouped && !shadow {
                    crate::blue()
                } else {
                    crate::red()
                };
                assert_eq!(colors, [expected], "grouped={grouped} shadow={shadow}");
                if shadow || !changed {
                    assert_eq!(renders.get(), before);
                }
            }
        }
    }

    #[gpui::test]
    fn deferred_children_of_a_reused_view_follow_an_outer_group(cx: &mut TestAppContext) {
        struct Panel(Rc<Cell<usize>>);

        impl Render for Panel {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.0.set(self.0.get() + 1);
                div().child(deferred(div().child(deferred(group_styled_square()))))
            }
        }

        struct Row(Entity<Panel>);

        impl Render for Row {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().group("row").size(px(100.)).child(
                    self.0
                        .clone()
                        .cached(StyleRefinement::default().size_full()),
                )
            }
        }

        let renders = Rc::new(Cell::new(0));
        let (row_view, cx) = cx.add_window_view({
            let renders = renders.clone();
            |_, cx| Row(cx.new(|_| Panel(renders)))
        });
        let square = point(px(10.), px(10.));
        let row = point(px(50.), px(50.));
        let outside = point(px(200.), px(200.));
        let colors = |window: &mut Window, _: &mut crate::App| painted_colors_at(window, square);

        cx.simulate_mouse_move(outside, None, Modifiers::none());
        let renders_before_reuse = renders.get();
        for _ in 0..2 {
            row_view.update(cx, |_, cx| cx.notify());
            cx.run_until_parked();
        }
        assert_eq!(
            renders.get(),
            renders_before_reuse,
            "panel should reuse its cache"
        );

        cx.simulate_mouse_move(row, None, Modifiers::none());
        assert_eq!(cx.update(colors), [crate::blue()]);

        row_view.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        cx.simulate_mouse_move(outside, None, Modifiers::none());
        assert_eq!(cx.update(colors), [crate::red()]);
    }

    #[gpui::test]
    fn test_deferred_draw_paints_with_the_inherited_text_style(cx: &mut TestAppContext) {
        struct View(Rc<Cell<Option<crate::Hsla>>>);

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let painted_color = self.0.clone();
                div().text_color(crate::red()).child(deferred(canvas(
                    |_, _, _| {},
                    move |_, _, window, _| painted_color.set(Some(window.text_style().color)),
                )))
            }
        }

        let painted_color = Rc::new(Cell::new(None));
        let (_, cx) = cx.add_window_view({
            let painted_color = painted_color.clone();
            |_, _| View(painted_color)
        });
        cx.run_until_parked();

        assert_eq!(painted_color.get(), Some(crate::red()));
    }
}
