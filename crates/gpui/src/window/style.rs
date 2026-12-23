#[cfg(debug_assertions)]
use crate::BorderStyle;
use crate::{
    App, Bounds, Corners, Display, Edges, Fill, Hsla, Pixels, Point, ScaledPixels, Style, Window,
    color::BackgroundTag, point, px, quad,
};

/// Use this struct for interfacing with the 'debug_below' styling from your own elements.
/// If a parent element has this style set on it, then this struct will be set as a global in
/// GPUI.
#[cfg(debug_assertions)]
pub struct DebugBelow;

#[cfg(debug_assertions)]
impl crate::Global for DebugBelow {}

impl Style {
    /// Paints the background of an element styled with this style.
    pub fn paint(
        &self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
        continuation: impl FnOnce(&mut Window, &mut App),
    ) {
        // A hidden element has no size, but the spread of its shadow would still show.
        if self.display == Display::None {
            continuation(window, cx);
            return;
        }

        // A nested `debug_below` must leave the global to the outermost one.
        #[cfg(debug_assertions)]
        let sets_debug_below = self.debug_below && !cx.has_global::<DebugBelow>();
        #[cfg(debug_assertions)]
        if sets_debug_below {
            cx.set_global(DebugBelow)
        }

        #[cfg(debug_assertions)]
        if self.debug || cx.has_global::<DebugBelow>() {
            window.paint_quad(crate::outline(bounds, crate::red(), BorderStyle::default()));
        }

        let rem_size = window.rem_size();
        let corner_radii = self
            .corner_radii
            .to_pixels(rem_size)
            .clamp_radii_for_quad_size(bounds.size);

        window.paint_drop_shadows(bounds, corner_radii, &self.box_shadow);

        let background_color = self.background.as_ref().and_then(Fill::color);
        if background_color.is_some_and(|color| !color.is_transparent()) {
            let mut border_color = match background_color {
                Some(color) => match color.tag {
                    BackgroundTag::Solid
                    | BackgroundTag::PatternSlash
                    | BackgroundTag::Checkerboard => color.solid,

                    BackgroundTag::LinearGradient => color
                        .colors
                        .first()
                        .map(|stop| stop.color)
                        .unwrap_or_default(),
                },
                None => Hsla::default(),
            };
            border_color.a = 0.;
            window.paint_quad(quad(
                bounds,
                corner_radii,
                background_color.unwrap_or_default(),
                Edges::default(),
                border_color,
                self.border_style,
            ));
        }

        if self.box_shadow.iter().any(|shadow| shadow.inset) {
            let (bounds, corner_radii) = self.inside_border(bounds, corner_radii, window);
            window.paint_inset_shadows(bounds, corner_radii, &self.box_shadow);
        }

        continuation(window, cx);

        if self.is_border_visible() {
            let border_widths = self.border_widths.to_pixels(rem_size);
            let mut background = self.border_color.unwrap_or_default();
            background.a = 0.;
            window.paint_quad(quad(
                bounds,
                corner_radii,
                background,
                border_widths,
                self.border_color.unwrap_or_default(),
                self.border_style,
            ));
        }

        #[cfg(debug_assertions)]
        if sets_debug_below {
            cx.remove_global::<DebugBelow>();
        }
    }

    /// The area inside the border, where CSS draws inset shadows. The border is painted
    /// last and would cover a shadow drawn under it.
    fn inside_border(
        &self,
        bounds: Bounds<Pixels>,
        corner_radii: Corners<Pixels>,
        window: &Window,
    ) -> (Bounds<Pixels>, Corners<Pixels>) {
        let border = self.border_widths.to_pixels(window.rem_size());
        if !self.border_widths.any(|width| !width.is_zero()) {
            return (bounds, corner_radii);
        }

        // Snapped like the border quad, so the two meet at every scale factor.
        let outer = window.snap_bounds(bounds);
        let widths = window.snap_border_widths(border);
        let near = outer.origin + point(widths.left, widths.top);
        let far = outer.bottom_right() - point(widths.right, widths.bottom);
        let far = point(far.x.max(near.x), far.y.max(near.y));
        let scale_factor = window.scale_factor();
        let unscale = |point: Point<ScaledPixels>| point.map(|edge| px(edge.0 / scale_factor));
        let inside = Bounds::from_corners(unscale(near), unscale(far));

        let inner_radius = |radius: Pixels, x: Pixels, y: Pixels| (radius - x.max(y)).max(px(0.));
        let corner_radii = Corners {
            top_left: inner_radius(corner_radii.top_left, border.left, border.top),
            top_right: inner_radius(corner_radii.top_right, border.right, border.top),
            bottom_right: inner_radius(corner_radii.bottom_right, border.right, border.bottom),
            bottom_left: inner_radius(corner_radii.bottom_left, border.left, border.bottom),
        }
        .clamp_radii_for_quad_size(inside.size);
        (inside, corner_radii)
    }

    fn is_border_visible(&self) -> bool {
        self.border_color
            .is_some_and(|color| !color.is_transparent())
            && self.border_widths.any(|length| !length.is_zero())
    }
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use crate::{
        Bounds, BoxShadow, Corners, TestAppContext, div, point, prelude::*, px, red, size,
    };

    #[gpui::test]
    fn inset_shadow_lies_inside_the_border(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
            let ring = BoxShadow::new(px(0.), px(0.), red())
                .spread_radius(px(2.))
                .inset();
            div()
                .size(px(50.))
                .border(px(4.))
                .border_color(red())
                .rounded(px(10.))
                .shadow(vec![ring])
        });
        cx.update(|window, _| {
            let scale = window.scale_factor();
            let [shadow] = window.rendered_frame.scene.shadows.as_slice() else {
                panic!("expected one shadow");
            };
            let inside = Bounds::new(point(px(4.), px(4.)), size(px(42.), px(42.)));
            assert_eq!(shadow.bounds, inside.scale(scale));
            assert_eq!(shadow.corner_radii, Corners::all(px(6.)).scale(scale));
        });
    }

    #[gpui::test]
    fn hidden_element_paints_no_shadow(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        for (hidden, shadows) in [(false, 1), (true, 0)] {
            cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
                let ring = BoxShadow::new(px(0.), px(0.), red()).spread_radius(px(2.));
                div().size_full().child(
                    div()
                        .size(px(50.))
                        .shadow(vec![ring])
                        .when(hidden, |element| element.hidden()),
                )
            });
            let painted = cx.update(|window, _| window.rendered_frame.scene.shadows.len());
            assert_eq!(painted, shadows, "hidden: {hidden}");
        }
    }

    #[gpui::test]
    fn nested_debug_below_keeps_outlining_later_siblings(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        let [single, nested] = [false, true].map(|nested| {
            cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
                div()
                    .size(px(50.))
                    .debug_below()
                    .child(
                        div()
                            .size(px(10.))
                            .when(nested, |inner| inner.debug_below()),
                    )
                    .child(div().size(px(10.)))
            });
            cx.update(|window, _| window.rendered_frame.scene.quads.len())
        });

        assert_ne!(single, 0);
        assert_eq!(nested, single);
    }
}
