mod winding;

use anyhow::{Error, bail};
use etagere::euclid::{Point2D, Vector2D};
use lyon_path::geom::{Angle, CubicBezierSegment, QuadraticBezierSegment, SvgArc};
use lyon_path::math::{Vector, vector};
use lyon_path::traits::SvgPathBuilder;
use lyon_path::{ArcFlags, Event, Polygon};
pub(crate) use winding::PathTiles;

pub use lyon_path::math::Transform;
pub use lyon_path::{FillRule, LineCap, LineJoin};

use crate::{Bounds, Pixels, Point, ScaledPixels, point, px};
use gpui_util::canonical_float_bits;
use std::{
    hash::{Hash, Hasher},
    sync::{Arc, Mutex, Weak},
};

/// Style of the PathBuilder
pub enum PathStyle {
    /// Stroke style
    Stroke(StrokeOptions),
    /// Fill style
    Fill(FillOptions),
}

/// How to stroke a path.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StrokeOptions {
    /// Width of the stroke.
    pub line_width: f32,
    /// Shape of the ends of open subpaths and dashes.
    pub line_cap: LineCap,
    /// Shape of corners.
    pub line_join: LineJoin,
    /// How long a miter join may get, as a multiple of the line width,
    /// before it is beveled instead.
    pub miter_limit: f32,
}

impl Default for StrokeOptions {
    fn default() -> Self {
        Self {
            line_width: 1.0,
            line_cap: LineCap::Butt,
            line_join: LineJoin::Miter,
            miter_limit: 4.0,
        }
    }
}

/// How to fill a path.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FillOptions {
    /// How overlapping contours combine into the filled region.
    pub fill_rule: FillRule,
}

impl Default for FillOptions {
    fn default() -> Self {
        Self {
            fill_rule: FillRule::EvenOdd,
        }
    }
}

/// A [`Path`] builder.
pub struct PathBuilder {
    raw: lyon_path::builder::WithSvg<lyon_path::BuilderImpl>,
    transform: Option<lyon_path::math::Transform>,
    /// PathStyle of the PathBuilder
    pub style: PathStyle,
    dash_array: Option<Vec<Pixels>>,
}

impl From<lyon_path::Builder> for PathBuilder {
    fn from(builder: lyon_path::Builder) -> Self {
        Self {
            raw: builder.with_svg(),
            ..Default::default()
        }
    }
}

impl From<lyon_path::builder::WithSvg<lyon_path::BuilderImpl>> for PathBuilder {
    fn from(raw: lyon_path::builder::WithSvg<lyon_path::BuilderImpl>) -> Self {
        Self {
            raw,
            ..Default::default()
        }
    }
}

impl From<lyon_path::math::Point> for Point<Pixels> {
    fn from(p: lyon_path::math::Point) -> Self {
        point(px(p.x), px(p.y))
    }
}

impl From<Point<Pixels>> for lyon_path::math::Point {
    fn from(p: Point<Pixels>) -> Self {
        lyon_path::math::point(p.x.0, p.y.0)
    }
}

impl From<Point<Pixels>> for Vector {
    fn from(p: Point<Pixels>) -> Self {
        vector(p.x.0, p.y.0)
    }
}

impl From<Point<Pixels>> for Point2D<f32, Pixels> {
    fn from(p: Point<Pixels>) -> Self {
        Point2D::new(p.x.0, p.y.0)
    }
}

impl Default for PathBuilder {
    fn default() -> Self {
        Self {
            raw: lyon_path::Path::builder().with_svg(),
            style: PathStyle::Fill(FillOptions::default()),
            transform: None,
            dash_array: None,
        }
    }
}

impl PathBuilder {
    /// Creates a new [`PathBuilder`] to build a Stroke path.
    pub fn stroke(width: Pixels) -> Self {
        Self {
            style: PathStyle::Stroke(StrokeOptions {
                line_width: width.0,
                ..Default::default()
            }),
            ..Self::default()
        }
    }

    /// Creates a new [`PathBuilder`] to build a Fill path.
    pub fn fill() -> Self {
        Self::default()
    }

    /// Sets the style of the [`PathBuilder`].
    pub fn with_style(self, style: PathStyle) -> Self {
        Self { style, ..self }
    }

    /// Sets the dash array of the [`PathBuilder`]. Fills ignore it.
    ///
    /// [MDN](https://developer.mozilla.org/en-US/docs/Web/SVG/Reference/Attribute/stroke-dasharray)
    pub fn dash_array(mut self, dash_array: &[Pixels]) -> Self {
        // If an odd number of values is provided, then the list of values is repeated to yield an even number of values.
        // Thus, 5,3,2 is equivalent to 5,3,2,5,3,2.
        let array = if dash_array.len() % 2 == 1 {
            let mut new_dash_array = dash_array.to_vec();
            new_dash_array.extend_from_slice(dash_array);
            new_dash_array
        } else {
            dash_array.to_vec()
        };

        self.dash_array = Some(array);
        self
    }

    /// Move the current point to the given point.
    #[inline]
    pub fn move_to(&mut self, to: Point<Pixels>) {
        self.raw.move_to(to.into());
    }

    /// Draw a straight line from the current point to the given point.
    #[inline]
    pub fn line_to(&mut self, to: Point<Pixels>) {
        self.raw.line_to(to.into());
    }

    /// Draw a curve from the current point to the given point, using the given control point.
    #[inline]
    pub fn curve_to(&mut self, to: Point<Pixels>, ctrl: Point<Pixels>) {
        self.raw.quadratic_bezier_to(ctrl.into(), to.into());
    }

    /// Adds a cubic Bézier to the [`Path`] given its two control points
    /// and its end point.
    #[inline]
    pub fn cubic_bezier_to(
        &mut self,
        to: Point<Pixels>,
        control_a: Point<Pixels>,
        control_b: Point<Pixels>,
    ) {
        self.raw
            .cubic_bezier_to(control_a.into(), control_b.into(), to.into());
    }

    /// Adds an elliptical arc.
    pub fn arc_to(
        &mut self,
        radii: Point<Pixels>,
        x_rotation: Pixels,
        large_arc: bool,
        sweep: bool,
        to: Point<Pixels>,
    ) {
        let arc = SvgArc {
            from: self.raw.current_position(),
            to: to.into(),
            radii: radii.into(),
            x_rotation: Angle::degrees(x_rotation.into()),
            flags: ArcFlags { large_arc, sweep },
        };
        // В SVG такая дуга пропускается. У нулевого отрезка могут быть видимые концы.
        if arc.from == arc.to {
            return;
        }
        if arc.is_straight_line() {
            self.raw.line_to(arc.to);
            return;
        }
        // Begins the path here if this is its first segment.
        self.raw.line_to(arc.from);
        // `WithSvg::arc_to` starts at the wrong angle when the radii differ.
        arc.for_each_quadratic_bezier_with_t(&mut |curve, range| {
            // Rounding can leave the last curve's end next to the requested point.
            let to = if range.end == 1.0 { arc.to } else { curve.to };
            self.raw.quadratic_bezier_to(curve.ctrl, to);
        });
    }

    /// Equivalent to `arc_to` in relative coordinates.
    pub fn relative_arc_to(
        &mut self,
        radii: Point<Pixels>,
        x_rotation: Pixels,
        large_arc: bool,
        sweep: bool,
        to: Point<Pixels>,
    ) {
        let to = self.raw.current_position() + Vector::from(to);
        self.arc_to(radii, x_rotation, large_arc, sweep, to.into());
    }

    /// Adds a polygon.
    pub fn add_polygon(&mut self, points: &[Point<Pixels>], closed: bool) {
        let points = points.iter().copied().map(|p| p.into()).collect::<Vec<_>>();
        self.raw.add_polygon(Polygon {
            points: points.as_ref(),
            closed,
        });
    }

    /// Close the current sub-path.
    #[inline]
    pub fn close(&mut self) {
        self.raw.close();
    }

    /// Applies a transform to the path.
    #[inline]
    pub fn transform(&mut self, transform: Transform) {
        if let Some(previous) = self.transform {
            self.transform = Some(previous.then(&transform));
        } else {
            self.transform = Some(transform);
        }
    }

    /// Applies a translation to the path.
    #[inline]
    pub fn translate(&mut self, to: Point<Pixels>) {
        if let Some(transform) = self.transform {
            self.transform = Some(transform.then_translate(Vector2D::new(to.x.0, to.y.0)));
        } else {
            self.transform = Some(Transform::translation(to.x.0, to.y.0))
        }
    }

    /// Applies a scale to the path.
    #[inline]
    pub fn scale(&mut self, scale: f32) {
        if let Some(transform) = self.transform {
            self.transform = Some(transform.then_scale(scale, scale));
        } else {
            self.transform = Some(Transform::scale(scale, scale));
        }
    }

    /// Applies a rotation to the path.
    ///
    /// The `angle` is in degrees value in the range 0.0 to 360.0.
    #[inline]
    pub fn rotate(&mut self, angle: f32) {
        let radians = angle.to_radians();
        if let Some(transform) = self.transform {
            self.transform = Some(transform.then_rotate(Angle::radians(radians)));
        } else {
            self.transform = Some(Transform::rotation(Angle::radians(radians)));
        }
    }

    /// Builds into a [`Path`].
    pub fn build(self) -> Result<Path, Error> {
        let (curves, fill_rule) = self.outline()?;
        Ok(Path::from_curves(curves, fill_rule))
    }

    /// The closed contours to fill, and the rule to fill them by.
    fn outline(self) -> Result<(Vec<PathCurve>, FillRule), Error> {
        let path = if let Some(transform) = self.transform {
            self.raw.build().transformed(&transform)
        } else {
            self.raw.build()
        };

        Ok(match self.style {
            PathStyle::Stroke(options) => (
                Self::stroke_outline(&path, &options, self.dash_array.as_deref())?,
                FillRule::NonZero,
            ),
            PathStyle::Fill(options) => (Self::fill_outline(&path)?, options.fill_rule),
        })
    }

    fn stroke_outline(
        path: &lyon_path::Path,
        options: &StrokeOptions,
        dash_array: Option<&[Pixels]>,
    ) -> Result<Vec<PathCurve>, Error> {
        let outline = skia_path(path)?
            .and_then(|skia_path| match dash_array {
                Some(dash_array) => {
                    let array = dash_array.iter().map(|length| length.0).collect();
                    match tiny_skia_path::StrokeDash::new(array, 0.0) {
                        Some(dash) => skia_path.dash(&dash, STROKE_RESOLUTION_SCALE),
                        // An invalid dash array strokes undashed, as in SVG.
                        None => Some(skia_path),
                    }
                }
                None => Some(skia_path),
            })
            .and_then(|skia_path| {
                skia_path.stroke(
                    &tiny_skia_path::Stroke {
                        width: options.line_width,
                        miter_limit: options.miter_limit,
                        line_cap: match options.line_cap {
                            LineCap::Butt => tiny_skia_path::LineCap::Butt,
                            LineCap::Square => tiny_skia_path::LineCap::Square,
                            LineCap::Round => tiny_skia_path::LineCap::Round,
                        },
                        line_join: match options.line_join {
                            LineJoin::Miter => tiny_skia_path::LineJoin::Miter,
                            LineJoin::MiterClip => tiny_skia_path::LineJoin::MiterClip,
                            LineJoin::Round => tiny_skia_path::LineJoin::Round,
                            LineJoin::Bevel => tiny_skia_path::LineJoin::Bevel,
                        },
                        dash: None,
                    },
                    STROKE_RESOLUTION_SCALE,
                )
            });
        let Some(outline) = outline else {
            return Ok(Vec::new());
        };

        let mut output = Outline::default();
        let at = |p: tiny_skia_path::Point| point(p.x, p.y);
        for segment in outline.segments() {
            match segment {
                tiny_skia_path::PathSegment::MoveTo(p) => output.move_to(at(p)),
                tiny_skia_path::PathSegment::LineTo(p) => output.line_to(at(p)),
                tiny_skia_path::PathSegment::QuadTo(ctrl, p) => output.curve_to(at(p), at(ctrl)),
                tiny_skia_path::PathSegment::CubicTo(ctrl1, ctrl2, p) => {
                    output.cubic_to(at(p), at(ctrl1), at(ctrl2))
                }
                tiny_skia_path::PathSegment::Close => output.close(),
            }
        }
        output.into_curves()
    }

    /// Convert a lyon path into a fill, closing every subpath.
    fn fill_outline(path: &lyon_path::Path) -> Result<Vec<PathCurve>, Error> {
        let mut output = Outline::default();
        let at = |p: lyon_path::math::Point| point(p.x, p.y);
        for event in path.iter() {
            match event {
                Event::Begin { at: p } => output.move_to(at(p)),
                Event::Line { to, .. } => output.line_to(at(to)),
                Event::Quadratic { ctrl, to, .. } => output.curve_to(at(to), at(ctrl)),
                Event::Cubic {
                    ctrl1, ctrl2, to, ..
                } => output.cubic_to(at(to), at(ctrl1), at(ctrl2)),
                Event::End { .. } => output.close(),
            }
        }
        output.into_curves()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(C)]
#[expect(missing_docs)]
pub struct PathCurve {
    pub p0: Point<f32>,
    pub p1: Point<f32>,
    pub a: Point<f32>,
    pub b: Point<f32>,
    pub sign: f32,
    pub pad: u32, // align to 8 bytes
}

#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(C)]
#[expect(missing_docs)]
pub struct PathTile {
    pub paint: u32,
    pub curve_start: u32,
    pub curve_count: u32,
    pub backdrop: i32,
    pub top_left: Point<f32>,
    pub bottom_right: Point<f32>,
    pub reference: Point<f32>,
    pub curves_top_left: Point<f32>,
    pub curves_bottom_right: Point<f32>,
}

impl Hash for PathCurve {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let Self {
            p0,
            p1,
            a,
            b,
            sign,
            pad,
        } = self;
        for point in [p0, p1, a, b] {
            hash_point(point, state);
        }
        canonical_float_bits(*sign).hash(state);
        pad.hash(state);
    }
}

impl Hash for PathTile {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let Self {
            paint,
            curve_start,
            curve_count,
            backdrop,
            top_left,
            bottom_right,
            reference,
            curves_top_left,
            curves_bottom_right,
        } = self;
        paint.hash(state);
        curve_start.hash(state);
        curve_count.hash(state);
        backdrop.hash(state);
        for point in [
            top_left,
            bottom_right,
            reference,
            curves_top_left,
            curves_bottom_right,
        ] {
            hash_point(point, state);
        }
    }
}

fn hash_point<H: Hasher>(point: &Point<f32>, state: &mut H) {
    let Point { x, y } = point;
    canonical_float_bits(*x).hash(state);
    canonical_float_bits(*y).hash(state);
}

/// A filled path, ready to paint. Build one with [`PathBuilder`].
#[derive(Clone, Debug)]
pub struct Path {
    data: Arc<PathData>,
}

#[derive(Debug)]
struct PathData {
    /// Closed contours of monotone curves, in logical pixels.
    curves: Box<[PathCurve]>,
    even_odd: bool,
    // Буферами владеют только отрисованные кадры. Сам контур их не удерживает.
    last_tiles: Mutex<Option<PaintedTiles>>,
}

#[derive(Debug)]
struct PaintedTiles {
    scale: f32,
    mask: Bounds<ScaledPixels>,
    complete: bool,
    tiles: Weak<PathTiles>,
}

impl Path {
    fn from_curves(curves: Vec<PathCurve>, fill_rule: FillRule) -> Self {
        Self {
            data: Arc::new(PathData {
                curves: curves.into_boxed_slice(),
                even_odd: matches!(fill_rule, FillRule::EvenOdd),
                last_tiles: Mutex::new(None),
            }),
        }
    }

    pub(crate) fn even_odd(&self) -> bool {
        self.data.even_odd
    }

    /// Bin the curves into tiles in device pixels, for painting at the given
    /// display scale.
    pub(crate) fn bin(&self, scale: f32) -> PathTiles {
        winding::bin(&self.data.curves, self.data.even_odd, scale)
    }

    pub(crate) fn visible_tiles(&self, scale: f32, mask: Bounds<ScaledPixels>) -> Arc<PathTiles> {
        // Один контур могут рисовать в разных окнах. При занятом кэше проще
        // пересчитать тайлы независимо, чем останавливать отрисовку.
        if let Ok(last) = self.data.last_tiles.try_lock()
            && let Some(PaintedTiles {
                scale: cached_scale,
                mask: cached_mask,
                complete,
                tiles,
            }) = &*last
            && *cached_scale == scale
            && let Some(tiles) = tiles.upgrade()
        {
            if *cached_mask == mask {
                return tiles;
            }
            // Сужение и расширение маски безопасны, пока обе оставляют
            // исходный набор тайлов целиком. Проверяем его вне блокировки.
            if *complete {
                drop(last);
                if tiles.all_visible(mask) {
                    return tiles;
                }
            }
        }

        let mut tiles = self.bin(scale);
        let total = tiles.tiles().len();
        tiles.retain_visible(mask);
        let tiles = Arc::new(tiles);
        if Arc::strong_count(&self.data) > 1
            && let Ok(mut last) = self.data.last_tiles.try_lock()
        {
            *last = Some(PaintedTiles {
                scale,
                mask,
                complete: tiles.tiles().len() == total,
                tiles: Arc::downgrade(&tiles),
            });
        }
        tiles
    }
}

/// A path's contours as monotone curves, collected by [`PathBuilder`].
#[derive(Default)]
struct Outline {
    curves: Vec<PathCurve>,
    start: Point<f32>,
    current: Point<f32>,
    non_finite: bool,
}

impl Outline {
    /// Whether segments through these points can be added.
    fn accepts(&mut self, points: &[Point<f32>]) -> bool {
        self.non_finite |= !points
            .iter()
            .all(|point| point.x.is_finite() && point.y.is_finite());
        !self.non_finite
    }

    /// Close the current contour and start a new one at the given point.
    fn move_to(&mut self, to: Point<f32>) {
        if !self.accepts(&[to]) {
            return;
        }
        self.close();
        self.start = to;
        self.current = to;
    }

    fn line_to(&mut self, to: Point<f32>) {
        if self.accepts(&[to]) && to != self.current {
            self.curves.push(PathCurve::line(self.current, to));
            self.current = to;
        }
    }

    fn curve_to(&mut self, to: Point<f32>, ctrl: Point<f32>) {
        if !self.accepts(&[to, ctrl]) || (to == self.current && ctrl == self.current) {
            return;
        }
        PathCurve::push_monotone(&mut self.curves, self.current, ctrl, to);
        self.current = to;
    }

    fn cubic_to(&mut self, to: Point<f32>, ctrl1: Point<f32>, ctrl2: Point<f32>) {
        /// Maximum error, in logical pixels.
        const TOLERANCE: f32 = 0.25;
        if !self.accepts(&[to, ctrl1, ctrl2]) {
            return;
        }
        let lyon_point = |p: Point<f32>| lyon_path::math::point(p.x, p.y);
        let cubic = CubicBezierSegment {
            from: lyon_point(self.current),
            ctrl1: lyon_point(ctrl1),
            ctrl2: lyon_point(ctrl2),
            to: lyon_point(to),
        };
        cubic.for_each_quadratic_bezier(TOLERANCE, &mut |quadratic| {
            self.curve_to(
                point(quadratic.to.x, quadratic.to.y),
                point(quadratic.ctrl.x, quadratic.ctrl.y),
            );
        });
    }

    /// Close the current contour with a straight line back to its start.
    fn close(&mut self) {
        let start = self.start;
        self.line_to(start);
    }

    /// The curves, with every contour closed.
    fn into_curves(mut self) -> Result<Vec<PathCurve>, Error> {
        if self.non_finite {
            bail!("path has a non-finite point");
        }
        self.close();
        Ok(self.curves)
    }
}

impl PathCurve {
    fn new(p0: Point<f32>, ctrl: Point<f32>, p1: Point<f32>, sign: f32) -> Self {
        Self {
            p0,
            p1,
            a: point(p0.x - 2.0 * ctrl.x + p1.x, p0.y - 2.0 * ctrl.y + p1.y),
            b: point(2.0 * (ctrl.x - p0.x), 2.0 * (ctrl.y - p0.y)),
            sign,
            pad: 0,
        }
    }

    /// A line, with exactly zero quadratic terms.
    fn line(from: Point<f32>, to: Point<f32>) -> Self {
        let (p0, p1, sign) = downward(from, to);
        Self {
            p0,
            p1,
            a: point(0.0, 0.0),
            b: point(p1.x - p0.x, p1.y - p0.y),
            sign,
            pad: 0,
        }
    }

    /// Split a quadratic segment at its extrema into xy-monotone curves.
    fn push_monotone(curves: &mut Vec<Self>, p0: Point<f32>, ctrl: Point<f32>, p1: Point<f32>) {
        let curve = QuadraticBezierSegment {
            from: lyon_path::math::point(p0.x, p0.y),
            ctrl: lyon_path::math::point(ctrl.x, ctrl.y),
            to: lyon_path::math::point(p1.x, p1.y),
        };
        // Unlike `split_range`, this also clamps each piece's control point
        // back into its endpoint box when rounding pushes it out.
        curve.for_each_monotonic(&mut |monotone| {
            let from = point(monotone.from.x, monotone.from.y);
            let to = point(monotone.to.x, monotone.to.y);
            if from == to {
                return;
            }
            // Horizontal curves are kept: upward rays cross them.
            let (p0, p1, sign) = downward(from, to);
            let ctrl = point(monotone.ctrl.x, monotone.ctrl.y);
            curves.push(Self::new(p0, ctrl, p1, sign));
        });
    }
}

#[test]
fn quadratic_stays_monotone_at_rounded_extremum() {
    let mut curves = Vec::new();
    PathCurve::push_monotone(&mut curves, point(0., 0.), point(4., 3.), point(8., 1.));

    assert_eq!(curves.len(), 2);
    let first = curves[0];
    assert_eq!(first.p1, curves[1].p1);
    assert_eq!(2. * first.a.y + first.b.y, 0.);
}

fn downward(from: Point<f32>, to: Point<f32>) -> (Point<f32>, Point<f32>, f32) {
    if from.y > to.y {
        (to, from, -1.0)
    } else {
        (from, to, 1.0)
    }
}

/// Strokes are expanded in logical pixels. tiny-skia keeps offset curves
/// within `0.25 / STROKE_RESOLUTION_SCALE` of exact, a quarter device pixel at
/// 2x, and flattens curves to within `0.5 / STROKE_RESOLUTION_SCALE` to measure
/// dashes. Round joins and caps ignore it: their arcs are approximated to 0.25
/// logical pixels.
const STROKE_RESOLUTION_SCALE: f32 = 2.0;

fn finite_point(point: lyon_path::math::Point) -> Result<(f32, f32), Error> {
    if point.x.is_finite() && point.y.is_finite() {
        Ok((point.x, point.y))
    } else {
        bail!("path has a non-finite point");
    }
}

/// Returns [`None`] for empty or overflowing geometry.
fn skia_path(path: &lyon_path::Path) -> Result<Option<tiny_skia_path::Path>, Error> {
    let mut builder = tiny_skia_path::PathBuilder::new();
    for event in path.iter() {
        match event {
            Event::Begin { at } => {
                let (x, y) = finite_point(at)?;
                builder.move_to(x, y);
            }
            Event::Line { to, .. } => {
                let (x, y) = finite_point(to)?;
                builder.line_to(x, y);
            }
            Event::Quadratic { ctrl, to, .. } => {
                let (cx, cy) = finite_point(ctrl)?;
                let (x, y) = finite_point(to)?;
                builder.quad_to(cx, cy, x, y);
            }
            Event::Cubic {
                ctrl1, ctrl2, to, ..
            } => {
                let (c1x, c1y) = finite_point(ctrl1)?;
                let (c2x, c2y) = finite_point(ctrl2)?;
                let (x, y) = finite_point(to)?;
                builder.cubic_to(c1x, c1y, c2x, c2y, x, y);
            }
            Event::End { close, .. } => {
                if close {
                    builder.close();
                }
            }
        }
    }
    Ok(builder.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Points along every curve of the path's outline.
    fn outline_points(builder: PathBuilder) -> Vec<Point<f32>> {
        let (curves, _) = builder.outline().unwrap();
        curves
            .iter()
            .flat_map(|curve| {
                (0..=8).map(|step| {
                    let t = step as f32 / 8.0;
                    point(
                        (curve.a.x * t + curve.b.x) * t + curve.p0.x,
                        (curve.a.y * t + curve.b.y) * t + curve.p0.y,
                    )
                })
            })
            .collect()
    }

    #[test]
    fn transform_applies_after_earlier_transforms() {
        let mut builder = PathBuilder::fill();
        builder.add_polygon(
            &[
                point(px(0.), px(0.)),
                point(px(1.), px(0.)),
                point(px(1.), px(1.)),
            ],
            true,
        );
        builder.translate(point(px(10.), px(0.)));
        builder.transform(Transform::scale(2., 2.));

        let points = outline_points(builder);
        let left = points.iter().map(|p| p.x).fold(f32::INFINITY, f32::min);
        let right = points.iter().map(|p| p.x).fold(f32::NEG_INFINITY, f32::max);
        assert_eq!((left, right), (20., 22.));
    }

    #[test]
    fn elliptical_arcs_follow_the_requested_ellipse() {
        let (center_x, center_y) = (200.0, 150.0);
        let (radius_x, radius_y) = (80.0, 30.0);
        for rotation in [0.0f32, 30.0, 90.0, 215.0] {
            let (sin, cos) = rotation.to_radians().sin_cos();
            let on_ellipse = |degrees: f32| {
                let (y, x) = degrees.to_radians().sin_cos();
                let (x, y) = (radius_x * x, radius_y * y);
                point(
                    px(center_x + cos * x - sin * y),
                    px(center_y + sin * x + cos * y),
                )
            };
            for start in [0.0, 40.0, 130.0, 250.0] {
                for relative in [false, true] {
                    // Two arcs that go all the way around.
                    let (from, to) = (on_ellipse(start), on_ellipse(start + 100.0));
                    let radii = point(px(radius_x), px(radius_y));
                    let mut builder = PathBuilder::fill();
                    builder.move_to(from);
                    if relative {
                        builder.relative_arc_to(radii, px(rotation), false, true, to - from);
                        builder.relative_arc_to(radii, px(rotation), true, true, from - to);
                    } else {
                        builder.arc_to(radii, px(rotation), false, true, to);
                        builder.arc_to(radii, px(rotation), true, true, from);
                    }

                    let mut extent = 0.0f32;
                    for p in outline_points(builder) {
                        let (x, y) = (p.x - center_x, p.y - center_y);
                        let x_on_axis = cos * x + sin * y;
                        let y_on_axis = cos * y - sin * x;
                        let distance = (x_on_axis / radius_x).hypot(y_on_axis / radius_y);
                        assert!(
                            (distance - 1.0).abs() < 0.01,
                            "rotation {rotation}, start {start}: {p:?} is off the ellipse"
                        );
                        extent = extent.max(x_on_axis.abs());
                    }
                    assert!(extent > radius_x * 0.99, "extent {extent}");
                }
            }
        }
    }

    #[test]
    fn coincident_svg_arc_endpoints_produce_no_stroke() {
        let start = point(px(20.), px(20.));
        let end = point(px(40.), px(20.));
        let radii = point(px(12.), px(8.));
        let zero = point(px(0.), px(0.));

        for line_cap in [LineCap::Round, LineCap::Square] {
            let stroke = || {
                let mut builder =
                    PathBuilder::default().with_style(PathStyle::Stroke(StrokeOptions {
                        line_width: 4.,
                        line_cap,
                        ..Default::default()
                    }));
                builder.move_to(start);
                builder
            };

            let mut absolute = stroke();
            absolute.arc_to(radii, px(0.), false, true, start);
            assert!(outline_points(absolute).is_empty(), "{line_cap:?}");

            let mut relative = stroke();
            relative.relative_arc_to(radii, px(0.), false, true, zero);
            assert!(outline_points(relative).is_empty(), "{line_cap:?}");

            let mut point_stroke = stroke();
            point_stroke.line_to(start);
            assert!(!outline_points(point_stroke).is_empty(), "{line_cap:?}");

            let mut zero_radius = stroke();
            zero_radius.arc_to(point(px(0.), radii.y), px(0.), false, true, end);
            let mut line = stroke();
            line.line_to(end);
            assert_eq!(outline_points(zero_radius), outline_points(line));
        }
    }

    /// An arc that stops just short of the requested point leaves a tiny
    /// closing edge, whose joins stick out of the stroke.
    #[test]
    fn stroked_circle_closes_without_a_spike() {
        let (center_x, center_y, radius, width) = (640.0, 480.0, 24.0, 8.0);
        let (sin, cos) = 5.0f32.to_radians().sin_cos();
        let from = point(px(center_x + radius * cos), px(center_y + radius * sin));
        let to = point(px(center_x - radius * cos), px(center_y - radius * sin));
        let radii = point(px(radius), px(radius));
        let mut builder = PathBuilder::stroke(px(width));
        builder.move_to(from);
        builder.arc_to(radii, px(0.), false, true, to);
        builder.arc_to(radii, px(0.), false, true, from);
        builder.close();

        let outer = outline_points(builder)
            .into_iter()
            .map(|p| (p.x - center_x).hypot(p.y - center_y))
            .fold(0.0, f32::max);
        assert!((outer - (radius + width / 2.0)).abs() < 0.2, "{outer}");
    }

    #[test]
    fn stroked_path_rejects_non_finite_points() {
        const HUGE: f32 = f32::MAX;
        let cases: [(&str, fn(PathBuilder) -> PathBuilder); 9] = [
            ("move inf", |mut b| {
                b.move_to(point(px(HUGE), px(0.)));
                b.line_to(point(px(10.), px(0.)));
                b.scale(2.);
                b
            }),
            ("single move inf", |mut b| {
                b.move_to(point(px(HUGE), px(0.)));
                b.scale(2.);
                b
            }),
            ("overwritten move inf", |mut b| {
                b.move_to(point(px(HUGE), px(0.)));
                b.move_to(point(px(0.), px(0.)));
                b.line_to(point(px(10.), px(0.)));
                b.scale(2.);
                b
            }),
            ("line inf", |mut b| {
                b.move_to(point(px(0.), px(0.)));
                b.line_to(point(px(HUGE), px(0.)));
                b.scale(2.);
                b
            }),
            ("quad ctrl inf", |mut b| {
                b.move_to(point(px(0.), px(0.)));
                b.curve_to(point(px(10.), px(0.)), point(px(HUGE), px(5.)));
                b.scale(2.);
                b
            }),
            ("quad to inf", |mut b| {
                b.move_to(point(px(0.), px(0.)));
                b.curve_to(point(px(HUGE), px(0.)), point(px(5.), px(5.)));
                b.scale(2.);
                b
            }),
            ("cubic ctrl1 inf", |mut b| {
                b.move_to(point(px(0.), px(0.)));
                b.cubic_bezier_to(
                    point(px(10.), px(0.)),
                    point(px(HUGE), px(5.)),
                    point(px(8.), px(5.)),
                );
                b.scale(2.);
                b
            }),
            ("cubic ctrl2 inf", |mut b| {
                b.move_to(point(px(0.), px(0.)));
                b.cubic_bezier_to(
                    point(px(10.), px(0.)),
                    point(px(3.), px(5.)),
                    point(px(HUGE), px(5.)),
                );
                b.scale(2.);
                b
            }),
            ("cubic to inf", |mut b| {
                b.move_to(point(px(0.), px(0.)));
                b.cubic_bezier_to(
                    point(px(HUGE), px(0.)),
                    point(px(3.), px(5.)),
                    point(px(8.), px(5.)),
                );
                b.scale(2.);
                b
            }),
        ];

        for (label, build_path) in cases {
            let Err(fill_err) = build_path(PathBuilder::fill()).build() else {
                panic!("{label}: fill should fail");
            };
            let Err(stroke_err) = build_path(PathBuilder::stroke(px(2.))).build() else {
                panic!("{label}: stroke should fail");
            };
            assert_eq!(stroke_err.to_string(), fill_err.to_string(), "{label}");
        }

        let nan_cases: [(&str, fn(PathBuilder) -> PathBuilder); 4] = [
            ("move nan", |mut b| {
                b.move_to(point(px(0.), px(0.)));
                b.translate(point(px(f32::NAN), px(0.)));
                b
            }),
            ("line nan", |mut b| {
                b.move_to(point(px(0.), px(0.)));
                b.line_to(point(px(10.), px(0.)));
                b.translate(point(px(f32::NAN), px(0.)));
                b
            }),
            ("quad nan", |mut b| {
                b.move_to(point(px(0.), px(0.)));
                b.curve_to(point(px(10.), px(0.)), point(px(5.), px(5.)));
                b.translate(point(px(f32::NAN), px(0.)));
                b
            }),
            ("cubic nan", |mut b| {
                b.move_to(point(px(0.), px(0.)));
                b.cubic_bezier_to(
                    point(px(10.), px(0.)),
                    point(px(3.), px(5.)),
                    point(px(8.), px(5.)),
                );
                b.translate(point(px(f32::NAN), px(0.)));
                b
            }),
        ];

        for (label, build_path) in nan_cases {
            let Err(fill_err) = build_path(PathBuilder::fill()).build() else {
                panic!("{label}: fill should fail");
            };
            let Err(stroke_err) = build_path(PathBuilder::stroke(px(2.))).build() else {
                panic!("{label}: stroke should fail");
            };
            assert_eq!(stroke_err.to_string(), fill_err.to_string(), "{label}");
        }

        let (empty, _) = PathBuilder::stroke(px(2.)).outline().unwrap();
        assert!(empty.is_empty());
        let mut single_move = PathBuilder::stroke(px(2.));
        single_move.move_to(point(px(1.), px(2.)));
        assert!(single_move.outline().unwrap().0.is_empty());
    }

    #[test]
    fn empty_dash_result_produces_empty_stroke() {
        let stroked_line = |length: f32, line_cap: LineCap, dash: &[Pixels]| {
            let mut builder = PathBuilder::default()
                .with_style(PathStyle::Stroke(StrokeOptions {
                    line_width: 4.,
                    line_cap,
                    ..Default::default()
                }))
                .dash_array(dash);
            builder.move_to(point(px(0.), px(0.)));
            builder.line_to(point(px(length), px(0.)));
            builder.outline().unwrap().0
        };

        assert!(stroked_line(25., LineCap::Butt, &[px(0.), px(10.)]).is_empty());
        assert!(!stroked_line(25., LineCap::Round, &[px(0.), px(10.)]).is_empty());
        assert!(!stroked_line(25., LineCap::Square, &[px(0.), px(10.)]).is_empty());

        assert!(stroked_line(100., LineCap::Butt, &[px(0.), px(1e-5)]).is_empty());
        assert!(stroked_line(2_000_002., LineCap::Butt, &[px(1.), px(1.)]).is_empty());
    }

    #[test]
    fn invalid_dash_array_strokes_undashed() {
        let stroked_line = |dash: Option<&[Pixels]>| {
            let mut builder = PathBuilder::stroke(px(4.));
            if let Some(dash) = dash {
                builder = builder.dash_array(dash);
            }
            builder.move_to(point(px(0.), px(0.)));
            builder.line_to(point(px(40.), px(0.)));
            builder.outline().unwrap().0
        };

        let solid = stroked_line(None);
        assert!(!solid.is_empty());

        for invalid in [
            &[][..],
            &[px(0.)][..],
            &[px(0.), px(0.)][..],
            &[px(-2.), px(5.)][..],
            &[px(f32::NAN), px(5.)][..],
        ] {
            assert_eq!(stroked_line(Some(invalid)), solid, "dash {invalid:?}");
        }
    }
}
