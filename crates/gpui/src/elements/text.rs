use crate::elements::interactivity::tooltip::{
    ActiveTooltip, rebuild_visible_tooltip, register_tooltip_mouse_handlers, set_tooltip_on_window,
};
use crate::{
    AnyView, App, Bounds, DispatchPhase, Element, ElementId, GlobalElementId, HighlightStyle,
    Hitbox, HitboxBehavior, HitboxId, InspectorElementId, IntoElement, LayoutId, MouseButton,
    MouseDownEvent, MouseExitEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, SharedString,
    Size, TextAlign, TextOverflow, TextRun, TextStyle, TooltipId, TruncateFrom, WhiteSpace, Window,
    WrapAffinity, WrappedLine, WrappedLineLayout, taffy::LeafMeasurement,
};
use anyhow::Context as _;
use gpui_util::ResultExt;
use itertools::Itertools;
use smallvec::SmallVec;
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    mem,
    ops::{Deref, DerefMut, Range},
    rc::Rc,
    sync::Arc,
};

/// An [`Element`] that renders text.
///
/// In general, [`Text`] objects should be created via the [`text`] macro:
/// ```rust
/// # use gpui::*;
/// # fn render() -> impl IntoElement {
/// div().child(text!("hello"))
/// # }
/// ```
/// ## IDs and Accessibility
///
/// [`Text`] elements have an ID. This ID is primarily used to produce nodes in
/// the accessibility tree, which allows the text to be visible to screen
/// readers and other assistive technologies.
///
/// This ID is stable across frames. If the same text, with the same ID, is
/// present in two consecutive frames, no updates are reported to the screen
/// reader. If the text changes, but the ID stays the same, then the screen
/// reader will be notified that a text node's content has changed. **However**,
/// if the ID changes, then the screen reader will be notified that a node has
/// been removed, and a new node has been added.
///
/// When using the [`text`] macro, each invocation of the macro will get a
/// unique ID, derived from its position in the source code (filename, line, and
/// column). For example:
/// ```rust
/// # use gpui::*;
/// let x = text!("hello");
/// let y = text!("hello");
/// // not equal, because different `text!` invocations produced them
/// assert_ne!(x.id(), y.id());
///
/// fn make_text(s: &str) -> Text { text!(s) }
/// let x = make_text("hello");
/// let y = make_text("hello");
/// // equal, because the same `text!` invocation produced them
/// assert_eq!(x.id(), y.id());
/// ```
/// When the contents of an invocation of [`text`] do not change, this
/// distinction is less relevant (with the caveat that you still need to take
/// care to ensure that duplicate IDs do not appear).
///
/// However, when a [`text`] invocation's argument *does* change, you should
/// consider whether this change should be reported as a node "updating its
/// contents", or an old node being destroyed and a new node being created.
#[derive(Debug, Clone)]
pub struct Text {
    id: Option<ElementId>,
    text: SharedString,
}

impl Text {
    /// Create a new [`Text`] element with a specific ID.
    ///
    /// If you want a unique ID to be assigned automatically, use the [`text`]
    /// macro. The docs for [`Text`] have more detail about choosing IDs.
    #[inline]
    pub const fn new(id: ElementId, text: SharedString) -> Self {
        Self { id: Some(id), text }
    }

    /// Create a new [`Text`] element that is inaccessible to screen readers.
    ///
    /// In order for text to be accessible to screen readers, it must have an ID
    /// provided. If you want text to be accessible, either use [`text`] to have
    /// an ID automatically assigned, or use [`Text::new`] to manually assign an
    /// ID.
    ///
    /// This function is intended for use inside custom UI components, where
    /// accessible properties may be set on parent containers.
    #[inline]
    pub const fn new_inaccessible(text: SharedString) -> Self {
        Self { id: None, text }
    }

    /// The ID of this [`Text`] element.
    #[inline]
    pub const fn id(&self) -> Option<&ElementId> {
        self.id.as_ref()
    }

    /// Produce a new [`Text`] with the given `id`.
    pub fn with_id(mut self, id: impl Into<ElementId>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// The text that this [`Text`] element will display.
    #[inline]
    pub const fn text(&self) -> &SharedString {
        &self.text
    }
}

impl Deref for Text {
    type Target = SharedString;
    fn deref(&self) -> &Self::Target {
        &self.text
    }
}

impl DerefMut for Text {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.text
    }
}

/// Trivial hash function for the location information produced by the [`text`]
/// macro. Not covered by semver guarantees. Performance is not particularly
/// significant because it's only used on small strings in const contexts.
#[doc(hidden)]
pub const fn __hash_text_macro_location_unstable_do_not_use(s: &'static str) -> u64 {
    const BASIS: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;

    let bytes = s.as_bytes();
    let mut hash = BASIS;
    let mut i = 0;
    while i < bytes.len() {
        hash ^= bytes[i] as u64;
        hash = hash.wrapping_mul(PRIME);
        i += 1;
    }
    hash
}

/// Create a new [`Text`] element.
///
/// ```rust
/// # use gpui::*;
/// let a = text!("hello");
/// let b = text!(id = "farewell-message", "hello");
///
/// ```
///
/// Text created with this macro is *accessible*. The macro generates an ID
/// based on the source location. See the docs for [`Text`] for a more in-depth
/// explanation of the significance of the ID of a [`Text`] element.
#[macro_export]
macro_rules! text {
    (id = $id:expr, $text:expr) => {{ $crate::Text::new($id.into(), $text.into()) }};
    ($text:expr) => {{
        const ID: &'static str = concat!(file!(), "/", line!(), ":", column!());
        const HASH: u64 = $crate::__hash_text_macro_location_unstable_do_not_use(ID);
        $crate::Text::new($crate::ElementId::Integer(HASH), $text.into())
    }};
}

impl Element for Text {
    type RequestLayoutState = TextLayout;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        self.id.clone()
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn a11y_role(&self) -> Option<accesskit::Role> {
        if self.id.is_some() {
            Some(accesskit::Role::Label)
        } else {
            None
        }
    }

    fn write_a11y_info(&self, node: &mut accesskit::Node) {
        node.set_value(self.text.to_string());
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        <SharedString as Element>::request_layout(&mut self.text, id, inspector_id, window, cx)
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        <SharedString as Element>::prepaint(
            &mut self.text,
            id,
            inspector_id,
            bounds,
            request_layout,
            window,
            cx,
        )
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        <SharedString as Element>::paint(
            &mut self.text,
            id,
            inspector_id,
            bounds,
            request_layout,
            prepaint,
            window,
            cx,
        );
    }
}

impl Element for &'static str {
    type RequestLayoutState = TextLayout;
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
        let state = TextLayout::default();
        let layout_id = state.layout(SharedString::new_static(self), None, window, cx);
        (layout_id, state)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        text_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        _cx: &mut App,
    ) {
        text_layout.prepaint(bounds, self, window)
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        text_layout: &mut TextLayout,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        text_layout.paint(self, window, cx)
    }
}

impl IntoElement for String {
    type Element = SharedString;

    fn into_element(self) -> Self::Element {
        self.into()
    }
}

impl IntoElement for Cow<'static, str> {
    type Element = SharedString;

    fn into_element(self) -> Self::Element {
        self.into()
    }
}

impl Element for SharedString {
    type RequestLayoutState = TextLayout;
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
        let state = TextLayout::default();
        let layout_id = state.layout(self.clone(), None, window, cx);
        (layout_id, state)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        text_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        _cx: &mut App,
    ) {
        text_layout.prepaint(bounds, self.as_ref(), window)
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        text_layout: &mut Self::RequestLayoutState,
        _: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        text_layout.paint(self.as_ref(), window, cx)
    }
}

/// Renders text with runs of different styles.
///
/// Callers are responsible for setting the correct style for each run.
/// For text with a uniform style, you can usually avoid calling this constructor
/// and just pass text directly.
pub struct StyledText {
    text: SharedString,
    runs: Option<Vec<TextRun>>,
    delayed_highlights: Option<Vec<(Range<usize>, HighlightStyle)>>,
    delayed_font_family_overrides: Option<Vec<(Range<usize>, SharedString)>>,
    layout: TextLayout,
}

impl StyledText {
    /// Construct a new styled text element from the given string.
    pub fn new(text: impl Into<SharedString>) -> Self {
        StyledText {
            text: text.into(),
            runs: None,
            delayed_highlights: None,
            delayed_font_family_overrides: None,
            layout: TextLayout::default(),
        }
    }

    /// Get the layout for this element. This can be used to map indices to pixels and vice versa.
    pub fn layout(&self) -> &TextLayout {
        &self.layout
    }

    /// Set the styling attributes for the given text, as well as
    /// as any ranges of text that have had their style customized.
    pub fn with_default_highlights(
        self,
        default_style: &TextStyle,
        highlights: impl IntoIterator<Item = (Range<usize>, HighlightStyle)>,
    ) -> Self {
        debug_assert!(
            self.delayed_highlights.is_none(),
            "Can't use `with_default_highlights` and `with_highlights`"
        );
        let runs = Self::compute_runs(&self.text, default_style, highlights);
        self.with_runs(runs)
    }

    /// Set the styling attributes for the given text, as well as
    /// as any ranges of text that have had their style customized.
    pub fn with_highlights(
        mut self,
        highlights: impl IntoIterator<Item = (Range<usize>, HighlightStyle)>,
    ) -> Self {
        debug_assert!(
            self.runs.is_none(),
            "Can't use `with_highlights` and `with_default_highlights`"
        );
        self.delayed_highlights = Some(
            highlights
                .into_iter()
                .inspect(|(run, _)| {
                    debug_assert!(self.text.is_char_boundary(run.start));
                    debug_assert!(self.text.is_char_boundary(run.end));
                })
                .collect::<Vec<_>>(),
        );
        self
    }

    fn compute_runs(
        text: &str,
        default_style: &TextStyle,
        highlights: impl IntoIterator<Item = (Range<usize>, HighlightStyle)>,
    ) -> Vec<TextRun> {
        let highlights = highlights.into_iter();
        let capacity = highlights.size_hint().0.saturating_add(1);
        Self::compute_runs_with_capacity(text, default_style, highlights, capacity)
    }

    fn compute_runs_with_capacity(
        text: &str,
        default_style: &TextStyle,
        highlights: impl IntoIterator<Item = (Range<usize>, HighlightStyle)>,
        capacity: usize,
    ) -> Vec<TextRun> {
        let mut runs = Vec::with_capacity(capacity);
        let base_run = default_style.to_run(0);
        let mut ix = 0;
        for (range, highlight) in highlights {
            if ix < range.start {
                debug_assert!(text.is_char_boundary(range.start));
                runs.push(TextRun {
                    len: range.start - ix,
                    ..base_run.clone()
                });
            }
            debug_assert!(text.is_char_boundary(range.end));
            runs.push(
                default_style
                    .clone()
                    .highlight(highlight)
                    .to_run(range.len()),
            );
            ix = range.end;
        }
        if ix < text.len() {
            runs.push(TextRun {
                len: text.len() - ix,
                ..base_run
            });
        }
        runs
    }

    /// Override the font family for specific byte ranges of the text.
    ///
    /// This is resolved lazily at layout time, so the overrides are applied
    /// on top of the inherited text style from the parent element.
    /// Can be combined with [`with_highlights`](Self::with_highlights).
    ///
    /// The overrides must be sorted by range start and non-overlapping.
    /// Each override range must fall on character boundaries.
    pub fn with_font_family_overrides(
        mut self,
        overrides: impl IntoIterator<Item = (Range<usize>, SharedString)>,
    ) -> Self {
        self.delayed_font_family_overrides = Some(
            overrides
                .into_iter()
                .inspect(|(range, _)| {
                    debug_assert!(self.text.is_char_boundary(range.start));
                    debug_assert!(self.text.is_char_boundary(range.end));
                })
                .collect(),
        );
        self
    }

    fn apply_font_family_overrides(
        runs: &mut Vec<TextRun>,
        overrides: &[(Range<usize>, SharedString)],
    ) {
        let mut overrides = overrides.iter().peekable();
        let mut split_runs = Vec::with_capacity(runs.len());
        let mut offset = 0;
        for mut run in runs.drain(..) {
            let run_end = offset + run.len;
            loop {
                let (piece_end, family) = match overrides.peek() {
                    Some((range, _)) if range.end <= offset => {
                        overrides.next();
                        continue;
                    }
                    Some((range, family)) if range.start <= offset => (range.end, Some(family)),
                    Some((range, _)) => (range.start, None),
                    None => (run_end, None),
                };
                let piece_end = piece_end.min(run_end);
                let len = piece_end - offset;
                offset = piece_end;
                if piece_end == run_end {
                    run.len = len;
                    if let Some(family) = family {
                        run.font.family = family.clone();
                    }
                    split_runs.push(run);
                    break;
                }
                let mut piece = run.clone();
                piece.len = len;
                if let Some(family) = family {
                    piece.font.family = family.clone();
                }
                split_runs.push(piece);
            }
        }
        *runs = split_runs;
    }

    /// Set the text runs for this piece of text.
    pub fn with_runs(mut self, runs: Vec<TextRun>) -> Self {
        let mut text = &*self.text;
        for run in &runs {
            text = text.get(run.len..).unwrap_or_else(|| {
                #[cfg(debug_assertions)]
                panic!("invalid text run. Text: '{text}', run: {run:?}");
                #[cfg(not(debug_assertions))]
                panic!("invalid text run");
            });
        }
        assert!(text.is_empty(), "invalid text run");
        self.runs = Some(runs);
        self
    }
}

impl Element for StyledText {
    type RequestLayoutState = ();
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
        let text_style = window.text_style();
        let font_family_overrides = self.delayed_font_family_overrides.take();
        let highlights = self.delayed_highlights.take();
        let mut runs = match self.runs.take() {
            Some(runs) => Some(MeasuredRuns::Explicit(runs)),
            None => highlights
                .filter(|highlights| !highlights.is_empty())
                .map(MeasuredRuns::Highlights),
        };

        if let Some(ref overrides) = font_family_overrides
            && !overrides.is_empty()
        {
            let mut explicit = match runs {
                Some(runs) => runs.resolve(&self.text, &text_style).into_owned(),
                None => vec![text_style.to_run(self.text.len())],
            };
            Self::apply_font_family_overrides(&mut explicit, overrides);
            runs = Some(MeasuredRuns::Explicit(explicit));
        }

        let layout_id =
            self.layout
                .layout_with_style(self.text.clone(), runs, text_style, window, cx);
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        _cx: &mut App,
    ) {
        self.layout.prepaint(bounds, &self.text, window)
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        _: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.layout.paint(&self.text, window, cx)
    }
}

/// The Layout for TextElement. This can be used to map indices to pixels and vice versa.
#[derive(Default, Clone)]
pub struct TextLayout(Rc<RefCell<Option<TextLayoutInner>>>);

#[derive(Clone, Copy)]
enum TextPaintPass {
    All,
    Background,
    Foreground,
}

struct TextLayoutInner {
    len: usize,
    lines: SmallVec<[WrappedLine; 1]>,
    line_height: Pixels,
    wrap_width: Option<Pixels>,
    truncate_width: Option<Pixels>,
    elisions: Option<Box<SmallVec<[TextElision; 1]>>>,
    size: Option<Size<Pixels>>,
    placement: Option<TextPlacement>,
}

/// Замена диапазона исходного текста вставкой.
#[derive(Clone)]
struct TextElision {
    /// Диапазон вставки в отображаемом тексте.
    affix: Range<usize>,
    /// The source index the affix stands for, on the same side of the cut as its style.
    affix_source_index: usize,
    /// Where the text after the affix starts in the source.
    resume_index: usize,
}

#[derive(Clone, Copy)]
struct TextPlacement {
    bounds: Bounds<Pixels>,
    align: TextAlign,
}

#[derive(PartialEq)]
enum MeasuredRuns {
    Explicit(Vec<TextRun>),
    /// Highlights over the inherited style. They only become runs when the text is measured,
    /// so text that hasn't changed since the last frame doesn't build any.
    Highlights(Vec<(Range<usize>, HighlightStyle)>),
}

impl MeasuredRuns {
    fn resolve(&self, text: &str, text_style: &TextStyle) -> Cow<'_, [TextRun]> {
        let highlights = match self {
            Self::Explicit(runs) => return Cow::Borrowed(runs),
            Self::Highlights(highlights) => highlights,
        };
        let mut run_count = 0;
        let mut ix = 0;
        for (range, _) in highlights {
            if ix < range.start {
                run_count += 1;
            }
            run_count += 1;
            ix = range.end;
        }
        if ix < text.len() {
            run_count += 1;
        }
        Cow::Owned(StyledText::compute_runs_with_capacity(
            text,
            text_style,
            highlights.iter().cloned(),
            run_count,
        ))
    }
}

/// What a text element's size depends on, and where its measurement is stored for
/// painting.
pub(crate) struct TextMeasure {
    text: SharedString,
    runs: Option<MeasuredRuns>,
    text_style: TextStyle,
    font_size: Pixels,
    line_height: Pixels,
    scale_factor: f32,
    font_generation: usize,
    element_state: TextLayout,
}

impl TextMeasure {
    /// Takes over the lines `previous` measured, so a text element that hasn't changed
    /// since the last frame can paint without being measured again.
    fn reuse_measurement(&mut self, previous: &mut TextMeasure) -> bool {
        if self.text != previous.text
            || self.font_size != previous.font_size
            || self.line_height != previous.line_height
            || self.scale_factor != previous.scale_factor
            || self.font_generation != previous.font_generation
            || self.runs != previous.runs
            || self.text_style != previous.text_style
        {
            return false;
        }
        // Whoever holds the previous frame's layout, such as an element reading it in an
        // event handler, keeps it; otherwise it is moved rather than copied.
        let measured = if Rc::strong_count(&previous.element_state.0) == 1 {
            previous.element_state.0.borrow_mut().take()
        } else {
            previous
                .element_state
                .0
                .borrow()
                .as_ref()
                .map(TextLayoutInner::clone_measurement)
        };
        let Some(mut measured) = measured else {
            return false;
        };
        measured.placement = None;
        *self.element_state.0.borrow_mut() = Some(measured);
        true
    }

    /// Measures the text. The size only depends on the measure's inputs and the space
    /// given, never on what was measured before.
    ///
    /// The final measurement's lines (`final_layout`, made after any sizing probes) are
    /// kept for painting, since Taffy may serve that measurement from its cache instead
    /// of measuring again, and a probe's lines would be painted in bounds that weren't
    /// computed from them.
    fn measure(
        &self,
        known_dimensions: Size<Option<Pixels>>,
        available_space: Size<crate::AvailableSpace>,
        final_layout: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> LeafMeasurement {
        let Self {
            text: source,
            runs,
            text_style,
            font_size,
            line_height,
            element_state,
            ..
        } = self;
        let text = source;
        let font_size = *font_size;
        let line_height = *line_height;
        let available_width = match available_space.width {
            crate::AvailableSpace::Definite(width) => Some(width),
            crate::AvailableSpace::MinContent | crate::AvailableSpace::MaxContent => None,
        };
        let width = known_dimensions.width.or(available_width);
        let wrap_width = match text_style.white_space {
            WhiteSpace::Normal => width,
            WhiteSpace::Nowrap => None,
        };

        // With nowrap, only a hard break can hide a row. Detect that cut even
        // during intrinsic measurements, when there is no width constraint.
        let hard_line_end = if text_style.white_space == WhiteSpace::Nowrap
            && matches!(text_style.text_overflow, Some(TextOverflow::Truncate(_)))
            && let Some(max_lines) = text_style.line_clamp
            && max_lines > 0
        {
            text.match_indices('\n')
                .nth(max_lines - 1)
                .map(|(ix, _)| ix)
        } else {
            None
        };

        let (truncate_width, truncation_affix, truncate_from) =
            if let Some(text_overflow) = text_style.text_overflow.as_ref() {
                let width = match (known_dimensions.width, text_style.line_clamp, text_overflow) {
                    // Middle truncation uses the combined width of the visible rows.
                    (None, Some(rows), TextOverflow::TruncateMiddle(_))
                        if text.split('\n').nth(rows).is_some() =>
                    {
                        available_width.map(|width| width * rows)
                    }
                    _ => width,
                };

                match text_overflow {
                    TextOverflow::Truncate(s) => (width, s.as_ref(), TruncateFrom::End),
                    TextOverflow::TruncateStart(s) => (width, s.as_ref(), TruncateFrom::Start),
                    TextOverflow::TruncateMiddle(s) => (width, s.as_ref(), TruncateFrom::Middle),
                }
            } else {
                (None, "", TruncateFrom::End)
            };

        if let Some(text_layout) = element_state.0.borrow().as_ref()
            && let Some(size) = text_layout.size
            && wrap_width == text_layout.wrap_width
            && truncate_width == text_layout.truncate_width
        {
            return LeafMeasurement {
                size,
                first_baseline: first_baseline(&text_layout.lines, line_height),
            };
        }

        let default_run;
        let resolved_runs;
        let runs: &[TextRun] = if text_style.line_clamp == Some(0) {
            &[]
        } else {
            match runs {
                Some(runs) => {
                    resolved_runs = runs.resolve(text, text_style);
                    &resolved_runs
                }
                None => {
                    default_run = [text_style.to_run(text.len())];
                    &default_run
                }
            }
        };

        // Hard breaks past the clamp hide text whatever the width is, so text measured without
        // one needs room for the affix too. Use the rows as they are if they fit once shaped.
        let rows_before_hidden_breaks = match (text_style.white_space, &text_style.text_overflow) {
            (
                WhiteSpace::Normal,
                Some(TextOverflow::Truncate(_) | TextOverflow::TruncateStart(_)),
            ) => text_style
                .line_clamp
                .filter(|&rows| rows > 0 && text.split('\n').nth(rows).is_some()),
            (WhiteSpace::Normal, Some(TextOverflow::TruncateMiddle(_)) | None)
            | (WhiteSpace::Nowrap, _) => None,
        };
        let whole_rows = rows_before_hidden_breaks
            .map(|max_lines| {
                cx.text_system()
                    .line_wrapper(text_style.font(), font_size)
                    .truncate_wrapped_line_with_cuts(
                        text.clone(),
                        Pixels::MAX,
                        max_lines,
                        truncation_affix,
                        runs,
                        truncate_from,
                    )
            })
            .filter(|(visible, runs, _)| {
                wrap_width.is_none_or(|wrap_width| {
                    window
                        .text_system()
                        .shape_text(
                            visible.clone(),
                            font_size,
                            runs,
                            Some(wrap_width),
                            text_style.line_clamp,
                        )
                        .log_err()
                        .is_some_and(|lines| {
                            lines.len() == visible.split('\n').count()
                                && lines.iter().all(|line| line.content_width() <= wrap_width)
                        })
                })
            });

        // Middle truncation leaves one row of a wrapped paragraph. Hard lines that all
        // fit under the clamp keep their own rows, as without a clamp.
        let cuts_each_hard_line = truncate_from == TruncateFrom::Middle
            && text.contains('\n')
            && text_style
                .line_clamp
                .is_some_and(|max_lines| text.split('\n').nth(max_lines).is_none());

        let mut first_affix_len = truncation_affix.len();
        let (text, runs, cuts) = if text_style.line_clamp == Some(0) {
            (
                SharedString::default(),
                Cow::Borrowed(&[][..]),
                SmallVec::new(),
            )
        } else if text_style.white_space == WhiteSpace::Nowrap
            && truncate_from == TruncateFrom::Start
            && let Some(max_lines) = text_style.line_clamp
            && let Some((last_hidden_break, _)) = text.rmatch_indices('\n').nth(max_lines - 1)
        {
            // Shape the first visible row with its affix so kerning counts toward the fit.
            let start = last_hidden_break + 1;
            let prefix = if text[..start].trim().is_empty() {
                ""
            } else {
                truncation_affix
            };
            let visible = SharedString::from(format!("{prefix}{}", &text[start..]));
            let visible_runs =
                crate::text_system::truncate_runs(runs, 0..start, prefix, truncate_from);
            let lines = window
                .text_system()
                .shape_text(visible.clone(), font_size, &visible_runs, None, None)
                .log_err()
                .unwrap_or_default();
            let (shown, runs, mut cuts) = cx
                .text_system()
                .line_wrapper(text_style.font(), font_size)
                .truncate_hard_lines(
                    &visible,
                    &lines,
                    visible.len(),
                    truncate_width.unwrap_or(Pixels::MAX),
                    truncation_affix,
                    &visible_runs,
                    truncate_from,
                );
            // Cuts run from the last row to the first. Merge a cut on the first
            // row with the hidden prefix and map all cuts back to source bytes.
            if cuts.last().is_none_or(|cut| cut.start != 0) {
                // Скрытые пустые строки сдвигают индексы ссылок даже без многоточия.
                first_affix_len = prefix.len();
                cuts.push(0..prefix.len());
            }
            for cut in &mut cuts {
                if cut.start != 0 {
                    cut.start = start + cut.start.saturating_sub(prefix.len());
                }
                cut.end = start + cut.end.saturating_sub(prefix.len());
            }
            (shown, Cow::Owned(runs.into_owned()), cuts)
        } else if let Some(hard_line_end) = hard_line_end {
            let mut line_wrapper = cx.text_system().line_wrapper(text_style.font(), font_size);
            // As with wrapped text, blank lines past the clamp are dropped without an
            // affix, unless the last visible row overflows.
            let hides_text = !text[hard_line_end..].trim().is_empty();
            let row_affix = if hides_text { truncation_affix } else { "" };
            // Cutting the row sums per-character advances, so first check whether it fits
            // as it is once shaped.
            let whole_row = Some(line_wrapper.truncate_at_hard_break(
                text,
                hard_line_end,
                None,
                row_affix,
                runs,
            ))
            .filter(|(visible, runs)| {
                truncate_width.is_none_or(|truncate_width| {
                    window
                        .text_system()
                        .shape_text(visible.clone(), font_size, runs, None, None)
                        .log_err()
                        .and_then(|lines| lines.last().map(|line| line.width()))
                        .is_some_and(|width| width <= truncate_width)
                })
            });
            let (text, runs, mut cuts) = match whole_row {
                Some((text, runs)) if !hides_text => (text, runs, SmallVec::new()),
                whole_row => {
                    let (text, runs) = whole_row.unwrap_or_else(|| {
                        line_wrapper.truncate_at_hard_break(
                            text,
                            hard_line_end,
                            truncate_width,
                            truncation_affix,
                            runs,
                        )
                    });
                    let removed = text.len() - truncation_affix.len()..source.len();
                    (text, runs, SmallVec::from_buf([removed]))
                }
            };
            // The lines above the last visible one are cut on their own, as without a clamp.
            if let Some(truncate_width) = truncate_width
                && let Some(last_break) = source[..hard_line_end].rfind('\n')
                && let Some(lines) = window
                    .text_system()
                    .shape_text(text.clone(), font_size, &runs, None, None)
                    .log_err()
            {
                let rows_above = source[..hard_line_end].matches('\n').count();
                let (text, runs, cuts_above) = line_wrapper.truncate_hard_lines(
                    &text,
                    &lines[..rows_above],
                    last_break,
                    truncate_width,
                    truncation_affix,
                    &runs,
                    truncate_from,
                );
                cuts.extend(cuts_above);
                (text, Cow::Owned(runs.into_owned()), cuts)
            } else {
                (text, Cow::Owned(runs), cuts)
            }
        } else if let Some(whole_rows) = whole_rows {
            whole_rows
        } else if truncate_width.is_some()
            && let Some(max_lines) = text_style.line_clamp
            && let Some(wrap_width) = wrap_width
            && let Some(lines) = window
                .text_system()
                .shape_text(
                    text.clone(),
                    font_size,
                    runs,
                    Some(wrap_width),
                    Some(match truncate_from {
                        TruncateFrom::Start | TruncateFrom::End => max_lines,
                        // Middle truncation leaves a single row.
                        TruncateFrom::Middle => 1,
                    }),
                )
                .log_err()
            && lines.len() == text.split('\n').count()
            && lines.iter().all(|line| line.content_width() <= wrap_width)
        {
            // The truncation below sums per-character advances, which can cut
            // text that fits once shaped.
            (text.clone(), Cow::Borrowed(runs), SmallVec::new())
        } else if let Some(truncate_width) = truncate_width {
            // Taking a wrapper from the pool locks it twice and moves its
            // character width cache around, so only do it when truncating.
            let mut line_wrapper = cx.text_system().line_wrapper(text_style.font(), font_size);
            if let Some(max_lines) = text_style.line_clamp
                && let Some(wrap_width) = wrap_width
                && !cuts_each_hard_line
            {
                line_wrapper.truncate_wrapped_line_with_cuts(
                    text.clone(),
                    wrap_width,
                    max_lines,
                    truncation_affix,
                    runs,
                    truncate_from,
                )
            } else if text.contains('\n')
                && text_style
                    .line_clamp
                    .is_none_or(|max_lines| text.split('\n').nth(max_lines).is_none())
                && let Some(lines) = window
                    .text_system()
                    .shape_text(text.clone(), font_size, runs, None, None)
                    .log_err()
            {
                line_wrapper.truncate_hard_lines(
                    text,
                    &lines,
                    text.len(),
                    truncate_width,
                    truncation_affix,
                    runs,
                    truncate_from,
                )
            } else if let Some(unclipped) = window
                .text_system()
                .shape_text(text.clone(), font_size, runs, None, None)
                .log_err()
                && unclipped
                    .iter()
                    .all(|line| line.size(line_height).width <= truncate_width)
            {
                // The truncation decision below sums per-character advances,
                // which overestimates the shaped width (no kerning), truncating
                // text that fits exactly in its measured width. Skip truncation
                // whenever the honestly-shaped text fits; the shaping result
                // comes from the line layout cache when the same text was
                // already measured untruncated this frame.
                (text.clone(), Cow::Borrowed(runs), SmallVec::new())
            } else {
                line_wrapper.truncate_line_with_cuts(
                    text.clone(),
                    truncate_width,
                    truncation_affix,
                    runs,
                    truncate_from,
                )
            }
        } else {
            (text.clone(), Cow::Borrowed(runs), SmallVec::new())
        };
        if truncate_from == TruncateFrom::Start
            && let [cut] = cuts.as_slice()
            && cut.start == 0
            && source.len() - cut.end == text.len()
        {
            first_affix_len = 0;
        }
        let mut elisions = SmallVec::new();
        let mut shown_end = 0;
        let mut source_end = 0;
        for removed in cuts.into_iter().rev() {
            let shown_start = shown_end + (removed.start - source_end);
            let affix_len = if removed.start == 0 {
                first_affix_len
            } else {
                truncation_affix.len()
            };
            shown_end = shown_start + affix_len;
            source_end = removed.end;
            let affix_source_index = match truncate_from {
                TruncateFrom::Start => source.floor_char_boundary(removed.end.saturating_sub(1)),
                TruncateFrom::End | TruncateFrom::Middle => removed.start,
            };
            elisions.push(TextElision {
                affix: shown_start..shown_end,
                affix_source_index,
                resume_index: source_end,
            });
        }
        // Text that fails to shape is measured as empty.
        let lines = window
            .text_system()
            .shape_text(
                text,
                font_size,
                &runs,
                wrap_width,            // Wrap if we know the width.
                text_style.line_clamp, // Limit the number of lines if line_clamp is set.
            )
            .log_err()
            .unwrap_or_default();

        let mut size: Size<Pixels> = Size::default();
        let mut len = lines.len().saturating_sub(1);
        for line in &lines {
            len += line.len();
            let line_size = line.size(line_height);
            size.height += line_size.height;
            size.width = size.width.max(line_size.width);
        }
        let first_baseline = first_baseline(&lines, line_height);
        if final_layout || element_state.0.borrow().is_none() {
            element_state.0.borrow_mut().replace(TextLayoutInner {
                lines,
                len,
                line_height,
                wrap_width,
                truncate_width,
                elisions: (!elisions.is_empty()).then(|| Box::new(elisions)),
                size: Some(size),
                placement: None,
            });
        }
        LeafMeasurement {
            size,
            first_baseline,
        }
    }
}

/// The baseline the first of `lines` is painted on, measured from the top of the text.
fn first_baseline(lines: &[WrappedLine], line_height: Pixels) -> Option<Pixels> {
    let line = lines.first()?;
    Some(line.unwrapped_layout.baseline_offset(line_height))
}

impl TextLayoutInner {
    fn clone_measurement(&self) -> Self {
        Self {
            len: self.len,
            lines: self
                .lines
                .iter()
                .map(|line| WrappedLine {
                    layout: line.layout.clone(),
                    text: line.text.clone(),
                    decoration_runs: line.decoration_runs.clone(),
                })
                .collect(),
            line_height: self.line_height,
            wrap_width: self.wrap_width,
            truncate_width: self.truncate_width,
            elisions: self.elisions.clone(),
            size: self.size,
            placement: None,
        }
    }
}

impl TextLayout {
    fn layout(
        &self,
        text: SharedString,
        runs: Option<MeasuredRuns>,
        window: &mut Window,
        cx: &mut App,
    ) -> LayoutId {
        let text_style = window.text_style();
        self.layout_with_style(text, runs, text_style, window, cx)
    }

    fn layout_with_style(
        &self,
        text: SharedString,
        runs: Option<MeasuredRuns>,
        text_style: TextStyle,
        window: &mut Window,
        _: &mut App,
    ) -> LayoutId {
        window.request_keyed_measure(
            &crate::Style::default(),
            self.measurement_with_style(text, runs, text_style, window),
            TextMeasure::reuse_measurement,
            TextMeasure::measure,
        )
    }

    #[cfg(test)]
    fn measurement(
        &self,
        text: SharedString,
        runs: Option<Vec<TextRun>>,
        window: &Window,
    ) -> TextMeasure {
        self.measurement_with_style(
            text,
            runs.map(MeasuredRuns::Explicit),
            window.text_style(),
            window,
        )
    }

    fn measurement_with_style(
        &self,
        text: SharedString,
        runs: Option<MeasuredRuns>,
        text_style: TextStyle,
        window: &Window,
    ) -> TextMeasure {
        let font_size = text_style.font_size.to_pixels(window.rem_size());
        let line_height = window.pixel_snap(
            text_style
                .line_height
                .to_pixels(font_size.into(), window.rem_size()),
        );

        TextMeasure {
            text,
            runs,
            text_style,
            font_size,
            line_height,
            scale_factor: window.scale_factor(),
            font_generation: window.text_system().font_generation(),
            element_state: self.clone(),
        }
    }

    fn prepaint(&self, bounds: Bounds<Pixels>, text: &str, window: &Window) {
        let mut element_state = self.0.borrow_mut();
        let element_state = element_state
            .as_mut()
            .with_context(|| format!("measurement has not been performed on {text}"))
            .unwrap();
        element_state.placement = Some(TextPlacement {
            bounds,
            align: window.text_style().text_align,
        });
    }

    fn paint(&self, text: &str, window: &mut Window, cx: &mut App) {
        self.paint_lines(TextPaintPass::All, window, cx)
            .with_context(|| format!("failed to paint {text}"))
            .unwrap();
    }

    /// Paints the backgrounds of the text runs without the glyphs, so that callers can paint
    /// content, such as highlights, between the backgrounds and the text. Follow it with
    /// [`Self::paint_foreground`] to paint the glyphs.
    pub fn paint_background(&self, window: &mut Window, cx: &mut App) -> anyhow::Result<()> {
        self.paint_lines(TextPaintPass::Background, window, cx)
    }

    /// Paints the glyphs and decorations of the text without the run backgrounds.
    pub fn paint_foreground(&self, window: &mut Window, cx: &mut App) -> anyhow::Result<()> {
        self.paint_lines(TextPaintPass::Foreground, window, cx)
    }

    fn paint_lines(
        &self,
        pass: TextPaintPass,
        window: &mut Window,
        cx: &mut App,
    ) -> anyhow::Result<()> {
        let element_state = self.0.borrow();
        let element_state = element_state
            .as_ref()
            .context("measurement has not been performed")?;
        let TextPlacement { bounds, align } = element_state
            .placement
            .context("prepaint has not been performed")?;

        let line_height = element_state.line_height;
        let mut line_origin = bounds.origin;
        for line in &element_state.lines {
            if matches!(pass, TextPaintPass::All | TextPaintPass::Background) {
                line.paint_background(line_origin, line_height, align, Some(bounds), window, cx)
                    .log_err();
            }
            if matches!(pass, TextPaintPass::All | TextPaintPass::Foreground) {
                line.paint(line_origin, line_height, align, Some(bounds), window, cx)
                    .log_err();
            }
            line_origin.y += line.size(line_height).height;
        }
        Ok(())
    }

    /// Get the byte index into the input of the pixel position.
    pub fn index_for_position(&self, position: Point<Pixels>) -> Result<usize, usize> {
        let element_state = self.0.borrow();
        let element_state = element_state
            .as_ref()
            .expect("measurement has not been performed");
        let TextPlacement { bounds, align } = element_state
            .placement
            .expect("prepaint has not been performed");

        if position.y < bounds.top() {
            return Err(0);
        }

        let line_height = element_state.line_height;
        let mut line_origin = bounds.origin;
        let mut line_start_ix = 0;
        for line in &element_state.lines {
            let line_bottom = line_origin.y + line.size(line_height).height;
            if position.y < line_bottom {
                return line
                    .placed(line_height, align, bounds.size.width)
                    .at(line_origin)
                    .index_for_position(position)
                    .map(|index| line_start_ix + index)
                    .map_err(|index| line_start_ix + index);
            }
            line_origin.y = line_bottom;
            line_start_ix += line.len() + 1;
        }

        Err(line_start_ix.saturating_sub(1))
    }

    /// Like [`Self::index_for_position`], but returns an index into the text as it was before
    /// truncation, or `None` if there is no text at the position.
    fn source_index_for_position(&self, position: Point<Pixels>) -> Option<usize> {
        let index = self.index_for_position(position).ok()?;
        let element_state = self.0.borrow();
        let Some(elisions) = element_state.as_ref()?.elisions.as_deref() else {
            return Some(index);
        };
        let end = elisions.partition_point(|elision| elision.affix.start <= index);
        let elision = elisions[..end].last();
        Some(match elision {
            Some(elision) if index < elision.affix.end => elision.affix_source_index,
            Some(elision) => elision.resume_index + (index - elision.affix.end),
            None => index,
        })
    }

    /// Get the pixel position for the given byte index.
    pub fn position_for_index(&self, index: usize) -> Option<Point<Pixels>> {
        let element_state = self.0.borrow();
        let element_state = element_state
            .as_ref()
            .expect("measurement has not been performed");
        let TextPlacement { bounds, align } = element_state
            .placement
            .expect("prepaint has not been performed");
        let line_height = element_state.line_height;

        let mut line_origin = bounds.origin;
        let mut line_start_ix = 0;

        for line in &element_state.lines {
            let line_end_ix = line_start_ix + line.len();
            if index < line_start_ix {
                break;
            } else if index > line_end_ix {
                line_origin.y += line.size(line_height).height;
                line_start_ix = line_end_ix + 1;
                continue;
            } else {
                let ix_within_line = index - line_start_ix;
                return line
                    .placed(line_height, align, bounds.size.width)
                    .at(line_origin)
                    .position_for_index(ix_within_line, WrapAffinity::Upstream);
            }
        }

        None
    }

    /// Retrieve the layout for the line containing the given byte index.
    pub fn line_layout_for_index(&self, index: usize) -> Option<Arc<WrappedLineLayout>> {
        let element_state = self.0.borrow();
        let element_state = element_state
            .as_ref()
            .expect("measurement has not been performed");
        let mut line_start_ix = 0;

        for line in &element_state.lines {
            let line_end_ix = line_start_ix + line.len();
            if index < line_start_ix {
                break;
            } else if index > line_end_ix {
                line_start_ix = line_end_ix + 1;
                continue;
            } else {
                return Some(line.layout.clone());
            }
        }

        None
    }

    /// Retrieve all line layouts in source order.
    pub fn line_layouts(&self) -> SmallVec<[Arc<WrappedLineLayout>; 1]> {
        self.0
            .borrow()
            .as_ref()
            .expect("measurement has not been performed")
            .lines
            .iter()
            .map(|line| line.layout.clone())
            .collect()
    }

    /// The bounds of this layout.
    pub fn bounds(&self) -> Bounds<Pixels> {
        self.0.borrow().as_ref().unwrap().placement.unwrap().bounds
    }

    /// The line height for this layout.
    pub fn line_height(&self) -> Pixels {
        self.0.borrow().as_ref().unwrap().line_height
    }

    /// The UTF-8 length of the underlying text.
    pub fn len(&self) -> usize {
        self.0.borrow().as_ref().unwrap().len
    }

    /// The text for this layout.
    pub fn text(&self) -> String {
        self.0
            .borrow()
            .as_ref()
            .unwrap()
            .lines
            .iter()
            .map(|s| &s.text)
            .join("\n")
    }

    /// The text for this layout (with soft-wraps as newlines)
    pub fn wrapped_text(&self) -> String {
        let mut accumulator = String::new();

        for wrapped in self.0.borrow().as_ref().unwrap().lines.iter() {
            let mut seen = 0;
            for index in wrapped.source_breaks() {
                accumulator.push_str(&wrapped.text[seen..index]);
                accumulator.push('\n');
                seen = index;
            }
            accumulator.push_str(&wrapped.text[seen..]);
            accumulator.push('\n');
        }
        // Remove trailing newline
        accumulator.pop();
        accumulator
    }
}

/// A text element that can be interacted with.
pub struct InteractiveText {
    element_id: ElementId,
    text: StyledText,
    click_listener:
        Option<Box<dyn Fn(&[Range<usize>], InteractiveTextClickEvent, &mut Window, &mut App)>>,
    hover_listener: Option<Box<dyn Fn(Option<usize>, MouseMoveEvent, &mut Window, &mut App)>>,
    tooltip_builder: Option<Rc<dyn Fn(usize, &mut Window, &mut App) -> Option<AnyView>>>,
    tooltip_id: Option<TooltipId>,
    clickable_ranges: Vec<Range<usize>>,
}

struct InteractiveTextClickEvent {
    mouse_down_index: usize,
    mouse_up_index: usize,
}

#[derive(Clone, Copy)]
struct InteractiveTextPress {
    index: usize,
    generation: Option<u64>,
}

impl InteractiveTextPress {
    fn is_current(self, window: &Window) -> bool {
        self.generation == window.button_press_generation(MouseButton::Left)
    }
}

#[derive(Default)]
struct InteractiveTextPointerState {
    mouse_down: Cell<Option<InteractiveTextPress>>,
    hovered_index: Cell<Option<usize>>,
}

#[derive(Default)]
struct InteractiveTextTooltipState {
    painted_text: SharedString,
    active_tooltip: Rc<RefCell<Option<ActiveTooltip>>>,
    long_press_tooltip_active: Rc<Cell<bool>>,
    /// The text and its hitbox from the latest prepaint. A tooltip is checked and built
    /// after the frame that scheduled it, when the text may have moved or been covered.
    tooltip_source: Rc<RefCell<Option<(TextLayout, HitboxId)>>>,
}

#[doc(hidden)]
#[derive(Default)]
pub struct InteractiveTextState {
    pointer: Option<Rc<InteractiveTextPointerState>>,
    tooltip: Option<Box<InteractiveTextTooltipState>>,
}

/// InteractiveTest is a wrapper around StyledText that adds mouse interactions.
impl InteractiveText {
    /// Creates a new InteractiveText from the given text.
    pub fn new(id: impl Into<ElementId>, text: StyledText) -> Self {
        Self {
            element_id: id.into(),
            text,
            click_listener: None,
            hover_listener: None,
            tooltip_builder: None,
            tooltip_id: None,
            clickable_ranges: Vec::new(),
        }
    }

    /// on_click is called when the user clicks on one of the given ranges, passing the index of
    /// the clicked range.
    pub fn on_click(
        mut self,
        ranges: Vec<Range<usize>>,
        listener: impl Fn(usize, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.click_listener = Some(Box::new(move |ranges, event, window, cx| {
            for (range_ix, range) in ranges.iter().enumerate() {
                if range.contains(&event.mouse_down_index) && range.contains(&event.mouse_up_index)
                {
                    listener(range_ix, window, cx);
                }
            }
        }));
        self.clickable_ranges = ranges;
        self
    }

    /// on_hover is called when the mouse moves over a character within the text, passing the
    /// index of the hovered character, or None if the mouse leaves the text.
    pub fn on_hover(
        mut self,
        listener: impl Fn(Option<usize>, MouseMoveEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.hover_listener = Some(Box::new(listener));
        self
    }

    /// tooltip lets you specify a tooltip for a given character index in the string.
    pub fn tooltip(
        mut self,
        builder: impl Fn(usize, &mut Window, &mut App) -> Option<AnyView> + 'static,
    ) -> Self {
        self.tooltip_builder = Some(Rc::new(builder));
        self
    }
}

impl Element for InteractiveText {
    type RequestLayoutState = ();
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        Some(self.element_id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn a11y_role(&self) -> Option<accesskit::Role> {
        Some(accesskit::Role::Label)
    }

    fn write_a11y_info(&self, node: &mut accesskit::Node) {
        node.set_value(self.text.text.to_string());
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.text.request_layout(None, inspector_id, window, cx)
    }

    fn prepaint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Hitbox {
        window.with_optional_state_mut::<InteractiveTextState, _>(
            global_id,
            |mut interactive_state, window| {
                if let Some(interactive_state) = interactive_state.as_deref_mut() {
                    if self.tooltip_builder.is_some() {
                        if let Some(tooltip) = &interactive_state.tooltip {
                            self.tooltip_id =
                                set_tooltip_on_window(&tooltip.active_tooltip, window);
                        }
                    } else if let Some(tooltip) = interactive_state.tooltip.take() {
                        // If there is no longer a tooltip builder, remove the active tooltip.
                        tooltip.long_press_tooltip_active.set(false);
                        tooltip.active_tooltip.take();
                    }
                }

                self.text
                    .prepaint(None, inspector_id, bounds, state, window, cx);
                let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
                // Window prepaint checks the active tooltip after this.
                if self.tooltip_builder.is_some()
                    && let Some(interactive_state) = interactive_state
                {
                    let tooltip = interactive_state.tooltip.get_or_insert_default();
                    *tooltip.tooltip_source.borrow_mut() =
                        Some((self.text.layout().clone(), hitbox.id));
                }
                hitbox
            },
        )
    }

    fn paint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        hitbox: &mut Hitbox,
        window: &mut Window,
        cx: &mut App,
    ) {
        let current_view = window.current_view();
        let text_layout = self.text.layout().clone();
        window.with_element_state_mut::<InteractiveTextState, _>(
            global_id.unwrap(),
            |interactive_state, window| {
                let interactive_state = interactive_state.get_or_insert_default();
                let pointer = interactive_state
                    .pointer
                    .get_or_insert_with(Rc::default)
                    .clone();
                if let Some(click_listener) = self.click_listener.take() {
                    let clickable_ranges: Rc<[Range<usize>]> =
                        mem::take(&mut self.clickable_ranges).into();
                    let is_over_link = {
                        let text_layout = text_layout.clone();
                        let clickable_ranges = clickable_ranges.clone();
                        move |window: &Window| {
                            text_layout
                                .source_index_for_position(window.mouse_position())
                                .is_some_and(|ix| {
                                    clickable_ranges.iter().any(|range| range.contains(&ix))
                                })
                        }
                    };
                    let painted_over_link = is_over_link(window);
                    if painted_over_link {
                        window.set_cursor_style(crate::CursorStyle::PointingHand, hitbox)
                    }
                    // `hovered_index` misses text that moved under a still pointer.
                    window.on_hover_input(move |window, cx| {
                        if is_over_link(window) != painted_over_link {
                            cx.notify(current_view);
                        }
                    });

                    window.on_mouse_event({
                        let hitbox = hitbox.clone();
                        let text_layout = text_layout.clone();
                        let pointer = pointer.clone();
                        move |event: &MouseDownEvent, phase, window, _| {
                            if phase == DispatchPhase::Bubble
                                && event.button == MouseButton::Left
                                && hitbox.is_hovered(window)
                                && let Some(index) =
                                    text_layout.source_index_for_position(event.position)
                            {
                                pointer.mouse_down.set(Some(InteractiveTextPress {
                                    index,
                                    generation: window.button_press_generation(event.button),
                                }));
                                window.refresh();
                            }
                        }
                    });

                    window.on_mouse_event({
                        let hitbox = hitbox.clone();
                        let text_layout = text_layout.clone();
                        let pointer = pointer.clone();
                        let mut captured_mouse_down = None;
                        move |event: &MouseUpEvent, phase, window, cx| {
                            if event.button != MouseButton::Left {
                                return;
                            }
                            match phase {
                                // Clear the press even if another handler stops propagation.
                                DispatchPhase::Capture => {
                                    let press = pointer.mouse_down.take();
                                    // A drop handler can consume the drag during bubbling.
                                    captured_mouse_down = press
                                        .filter(|press| {
                                            press.is_current(window) && !cx.has_active_drag()
                                        })
                                        .map(|press| press.index);
                                    if press.is_some() {
                                        window.refresh();
                                    }
                                }
                                DispatchPhase::Bubble => {
                                    if let Some(mouse_down_index) = captured_mouse_down.take()
                                        && hitbox.is_hovered(window)
                                        && let Some(mouse_up_index) =
                                            text_layout.source_index_for_position(event.position)
                                    {
                                        click_listener(
                                            &clickable_ranges,
                                            InteractiveTextClickEvent {
                                                mouse_down_index,
                                                mouse_up_index,
                                            },
                                            window,
                                            cx,
                                        );
                                    }
                                }
                            }
                        }
                    });
                }

                // Text can move under a still pointer, which no mouse move reports.
                let moved_index = ((self.hover_listener.is_some()
                    || self.tooltip_builder.is_some())
                    && pointer.hovered_index.get().is_some()
                    && !window.last_input_was_touch())
                .then(|| {
                    hitbox
                        .id
                        .is_hovered_ignoring_last_input(window)
                        .then(|| text_layout.source_index_for_position(window.mouse_position()))
                        .flatten()
                })
                .filter(|index| *index != pointer.hovered_index.get());

                let update_hover = Rc::new({
                    let hover_listener = self.hover_listener.take();
                    let pointer = pointer.clone();
                    move |updated: Option<usize>,
                          event: MouseMoveEvent,
                          window: &mut Window,
                          cx: &mut App| {
                        if pointer.hovered_index.replace(updated) != updated {
                            if let Some(hover_listener) = hover_listener.as_ref() {
                                hover_listener(updated, event, window, cx);
                            }
                            cx.notify(current_view);
                        }
                    }
                });

                if let Some(index) = moved_index {
                    let update_hover = update_hover.clone();
                    let event = MouseMoveEvent {
                        position: window.mouse_position(),
                        pressed_button: window
                            .is_mouse_button_pressed(MouseButton::Left)
                            .then_some(MouseButton::Left),
                        modifiers: window.modifiers(),
                    };
                    window.defer(cx, move |window, cx| update_hover(index, event, window, cx));
                }

                window.on_mouse_event({
                    let update_hover = update_hover.clone();
                    let hitbox = hitbox.clone();
                    let text_layout = text_layout.clone();
                    move |event: &MouseMoveEvent, phase, window, cx| {
                        let is_hovered = hitbox.is_hovered(window);
                        // Hover ends in the capture phase, because the element that is hovered now
                        // can stop the propagation of the event.
                        if phase != DispatchPhase::Bubble && is_hovered {
                            return;
                        }
                        let updated = if is_hovered {
                            text_layout.source_index_for_position(event.position)
                        } else {
                            None
                        };
                        update_hover(updated, event.clone(), window, cx);
                    }
                });

                // The pointer can leave without a final MouseMove. Clear hover before
                // another element can stop the exit event from bubbling.
                window.on_mouse_event(move |event: &MouseExitEvent, phase, window, cx| {
                    if phase == DispatchPhase::Capture {
                        let MouseExitEvent {
                            position,
                            pressed_button,
                            modifiers,
                        } = event.clone();
                        let event = MouseMoveEvent {
                            position,
                            pressed_button,
                            modifiers,
                        };
                        update_hover(None, event, window, cx);
                    }
                });

                if let Some(tooltip_builder) = self.tooltip_builder.clone() {
                    let tooltip = interactive_state.tooltip.get_or_insert_default();
                    let active_tooltip = tooltip.active_tooltip.clone();
                    let build_tooltip = Rc::new({
                        let tooltip_is_hoverable = false;
                        let tooltip_source = tooltip.tooltip_source.clone();
                        move |window: &mut Window, cx: &mut App| {
                            let text_layout = tooltip_source.borrow().as_ref()?.0.clone();
                            text_layout
                                .source_index_for_position(window.mouse_position())
                                .and_then(|position| tooltip_builder(position, window, cx))
                                .map(|view| (view, tooltip_is_hoverable))
                        }
                    });

                    let is_pressed = {
                        let pointer = pointer.clone();
                        move |window: &Window| {
                            pointer
                                .mouse_down
                                .get()
                                .is_some_and(|press| press.is_current(window))
                        }
                    };

                    // This is called during prepaint, before the window's hit test is updated,
                    // so test the hitboxes of this frame.
                    let check_is_hovered_during_prepaint = Rc::new({
                        let tooltip_source = tooltip.tooltip_source.clone();
                        let is_pressed = is_pressed.clone();
                        move |window: &Window| {
                            let position = window.mouse_position();
                            !window.last_input_was_keyboard()
                                && !is_pressed(window)
                                && tooltip_source.borrow().as_ref().is_some_and(
                                    |(text_layout, hitbox_id)| {
                                        hitbox_id.is_hovered_at(position, window)
                                            && text_layout.index_for_position(position).is_ok()
                                    },
                                )
                        }
                    });

                    let check_is_hovered = Rc::new({
                        let hitbox = hitbox.clone();
                        let text_layout = text_layout.clone();
                        move |window: &Window| {
                            text_layout
                                .index_for_position(window.mouse_position())
                                .is_ok()
                                && hitbox.is_hovered(window)
                                && !is_pressed(window)
                        }
                    });

                    window.on_mouse_event({
                        let hitbox = hitbox.clone();
                        let text_layout = text_layout.clone();
                        let active_tooltip = active_tooltip.clone();
                        let build_tooltip = build_tooltip.clone();
                        move |event: &MouseMoveEvent, phase, window, cx| {
                            // `hovered_index` keeps the previous character until the bubble phase.
                            if phase == DispatchPhase::Capture
                                && hitbox.is_hovered(window)
                                && pointer.hovered_index.get()
                                    != text_layout.source_index_for_position(event.position)
                            {
                                rebuild_visible_tooltip(
                                    &active_tooltip,
                                    &*build_tooltip,
                                    current_view,
                                    window,
                                    cx,
                                );
                            }
                        }
                    });

                    // The byte index can stay the same when different text replaces it.
                    let previous = mem::replace(&mut tooltip.painted_text, self.text.text.clone());
                    let visible_text_changed = self.tooltip_id.is_some()
                        && !window.last_input_was_touch()
                        && previous != self.text.text;
                    if moved_index.is_some() || visible_text_changed {
                        let active_tooltip = active_tooltip.clone();
                        let build_tooltip = build_tooltip.clone();
                        window.defer(cx, move |window, cx| {
                            rebuild_visible_tooltip(
                                &active_tooltip,
                                &*build_tooltip,
                                current_view,
                                window,
                                cx,
                            );
                        });
                    }

                    register_tooltip_mouse_handlers(
                        &active_tooltip,
                        self.tooltip_id,
                        build_tooltip,
                        check_is_hovered,
                        check_is_hovered_during_prepaint,
                        tooltip.long_press_tooltip_active.clone(),
                        None,
                        window,
                    );
                }

                self.text
                    .paint(None, inspector_id, bounds, &mut (), &mut (), window, cx);
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AppContext as _, DevicePixels, Font, FontId, FontMetrics, FontRun, GlyphId, InputEvent,
        LineLayout, NoopTextSystem, ParentElement as _, PlatformTextSystem, Render,
        RenderGlyphParams, Styled as _, TestAppContext, TextRenderingMode, div, point, px, size,
    };

    #[crate::test]
    fn text_layout_hit_tests_aligned_text(cx: &mut crate::TestAppContext) {
        let window = cx.add_empty_window();
        let origin = point(px(13.), px(23.));
        for align in [TextAlign::Center, TextAlign::Right] {
            let text = StyledText::new("AB");
            let layout = text.layout().clone();
            window.draw(origin, size(px(160.), px(100.)), |_, _| {
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .text_align(align)
                    .child(text)
            });

            let bounds = layout.bounds();
            let line = &layout.line_layouts()[0];
            let slack = bounds.size.width - line.width();
            assert!(slack > line.width());
            let offset = match align {
                TextAlign::Left => Pixels::ZERO,
                TextAlign::Center => slack / 2.,
                TextAlign::Right => slack,
            };
            let second_glyph_x = line.unwrapped_layout.x_for_index(1);
            assert_eq!(
                layout.position_for_index(1),
                Some(bounds.origin + point(offset + second_glyph_x, Pixels::ZERO)),
                "{align:?}"
            );
            assert_eq!(
                layout.index_for_position(
                    bounds.origin + point(offset + second_glyph_x + px(1.), px(1.))
                ),
                Ok(1),
                "{align:?}"
            );
            assert_eq!(
                layout.index_for_position(bounds.origin + point(px(1.), px(1.))),
                Err(0),
                "{align:?}"
            );
        }
    }

    #[crate::test]
    fn text_layout_excludes_lines_past_the_clamp(cx: &mut crate::TestAppContext) {
        let window = cx.add_empty_window();
        for (ellipsis, expected) in [(false, "α\nβ"), (true, "α\nβ…")] {
            let text = StyledText::new("α\nβ\nγ");
            let layout = text.layout().clone();
            window.draw(point(px(0.), px(0.)), size(px(160.), px(100.)), |_, _| {
                let container = div().w_full().line_clamp(2);
                let container = if ellipsis {
                    container.text_ellipsis()
                } else {
                    container
                };
                container.child(text)
            });
            assert_eq!(layout.text(), expected);
            assert_eq!(layout.len(), expected.len());
            assert_eq!(layout.line_layouts().len(), 2);
            assert!(layout.position_for_index(expected.len() + 1).is_none());
            let bottom = layout.bounds().origin + point(px(1.), layout.line_height() * 2.);
            assert_eq!(layout.index_for_position(bottom), Err(expected.len()));
        }
    }

    #[crate::test]
    fn text_layout_keeps_the_end_of_clamped_text_with_start_ellipsis(cx: &mut TestAppContext) {
        let window = cx.add_empty_window();
        // At 20px a character is 12px wide. Word wrapping and hard breaks leave parts
        // of rows empty, so two rows hold less than twice their width of text.
        let texts =
            [("zzzz aaaa bbbb cccc", 72.), ("abc\ndefgh\nij", 240.)].map(|(source, width)| {
                let text = StyledText::new(source);
                let layout = text.layout().clone();
                window.draw(point(px(0.), px(0.)), size(px(width), px(100.)), |_, _| {
                    div()
                        .w_full()
                        .text_size(px(20.))
                        .line_clamp(2)
                        .text_ellipsis_start()
                        .child(text)
                });
                layout.text()
            });
        assert_eq!(texts, ["…bbbb cccc", "…defgh\nij"]);
    }

    #[crate::test]
    fn text_layout_clamps_nowrap_text_with_end_ellipsis(cx: &mut crate::TestAppContext) {
        let window = cx.add_empty_window();
        for (text, max_lines, width, expected) in [
            ("a\nb", 1, 160., "a…"),
            ("a\r\nb", 1, 160., "a…"),
            ("a\nb", 0, 160., ""),
            ("a\nb", 2, 160., "a\nb"),
            ("a\nb\nc", 2, 160., "a\nb…"),
            ("a\n\nc", 2, 160., "a\n…"),
            ("long first row\nbbbb\nc", 2, 25., "l…\nb…"),
            ("long first row\nb\n\n", 2, 25., "l…\nb"),
            ("a\nbbbb\nc", 2, 13., "a\n…"),
            ("a\n", 1, 160., "a"),
            ("a\nb\r\n \n", 2, 160., "a\nb"),
            ("a\nbbbb\n", 2, 25., "a\nb…"),
        ] {
            let text = StyledText::new(text);
            let layout = text.layout().clone();
            window.draw(point(px(0.), px(0.)), size(px(width), px(100.)), |_, _| {
                div()
                    .w_full()
                    .text_size(px(20.))
                    .truncate()
                    .line_clamp(max_lines)
                    .child(text)
            });
            assert_eq!(layout.text(), expected, "clamp {max_lines}, width {width}");
            assert_eq!(layout.len(), expected.len());
            assert_eq!(layout.line_layouts().len(), max_lines);
            assert!(
                layout
                    .line_layouts()
                    .iter()
                    .all(|line| line.wrap_boundaries.is_empty())
            );
        }
    }

    #[crate::test]
    fn text_layout_truncates_fractional_overflow(cx: &mut TestAppContext) {
        let window = cx.add_empty_window();
        for (overflow, truncated, multiline) in [
            (TextOverflow::Truncate("…".into()), "a…", "a…\nd"),
            (TextOverflow::TruncateStart("…".into()), "…c", "…c\nd"),
        ] {
            for (source, width, expected) in [
                ("abc", 31., truncated),
                ("abc\nd", 31., multiline),
                ("abc", 31.5, "abc"),
                ("abc", 32., "abc"),
            ] {
                let text = StyledText::new(source);
                let layout = text.layout().clone();
                window.draw(point(px(0.), px(0.)), size(px(width), px(60.)), |_, _| {
                    div()
                        .w_full()
                        .text_size(px(17.5))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_overflow(overflow.clone())
                        .child(text)
                });
                assert_eq!(layout.text(), expected, "{source:?} at {width}px");
            }
        }
    }

    #[crate::test]
    fn text_layout_truncates_each_hard_line_on_its_own(cx: &mut TestAppContext) {
        let window = cx.add_empty_window();
        for (text, expected) in [
            ("abc\ndefghijkl", "abc\ndefgh…"),
            ("abcdefghijkl\nxy", "abcde…\nxy"),
            ("abcdefghij\nk\nlmnopqrstu", "abcde…\nk\nlmnop…"),
        ] {
            let text = StyledText::new(text);
            let layout = text.layout().clone();
            window.draw(point(px(0.), px(0.)), size(px(80.), px(100.)), |_, _| {
                div().w_full().text_size(px(20.)).truncate().child(text)
            });
            assert_eq!(layout.text(), expected);
            assert_eq!(layout.len(), expected.len());
        }

        let (red, blue) = (crate::red(), crate::blue());
        for (overflow, expected) in [
            (TextOverflow::Truncate("…".into()), "abcde…\nmnopq…"),
            (TextOverflow::TruncateStart("…".into()), "…hijkl\n…tuvwx"),
            (TextOverflow::TruncateMiddle("…".into()), "abc…l\nmno…x"),
        ] {
            let mut first = TextStyle::default().to_run("abcdefghijkl\n".len());
            first.color = red;
            let mut second = TextStyle::default().to_run("mnopqrstuvwx".len());
            second.color = blue;
            let text = StyledText::new("abcdefghijkl\nmnopqrstuvwx").with_runs(vec![first, second]);
            let layout = text.layout().clone();
            window.draw(point(px(0.), px(0.)), size(px(80.), px(100.)), |_, _| {
                div()
                    .w_full()
                    .text_size(px(20.))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_overflow(overflow)
                    .child(text)
            });

            assert_eq!(layout.text(), expected);
            let inner = layout.0.borrow();
            let lines = &inner.as_ref().unwrap().lines;
            for (line, color) in lines.iter().zip([red, blue]) {
                assert!(line.decoration_runs.iter().all(|run| run.color == color));
                let styled: u32 = line.decoration_runs.iter().map(|run| run.len).sum();
                assert_eq!(styled as usize, line.text.len());
            }
        }
    }

    #[crate::test]
    fn text_layout_drops_punctuation_before_a_hard_break_ellipsis(cx: &mut TestAppContext) {
        let window = cx.add_empty_window();
        // At 20px a character is 12px wide.
        for (white_space, text, width, expected) in [
            (WhiteSpace::Nowrap, "title:\nbody", 160., "title…"),
            (WhiteSpace::Nowrap, "ab cd\nx", 49., "ab…"),
            (WhiteSpace::Normal, "title:\nbody", 160., "title…"),
        ] {
            let text = StyledText::new(text);
            let layout = text.layout().clone();
            window.draw(point(px(0.), px(0.)), size(px(width), px(100.)), |_, _| {
                let mut row = div().w_full().text_size(px(20.)).truncate().line_clamp(1);
                row.text_style().white_space = Some(white_space);
                row.child(text)
            });
            assert_eq!(layout.text(), expected, "{white_space:?}, width {width}");
        }
    }

    #[crate::test]
    fn text_layout_middle_ellipsis_keeps_hard_lines_within_the_clamp(cx: &mut TestAppContext) {
        let window = cx.add_empty_window();
        // At 20px a character is 12px wide.
        for (text, expected) in [
            ("abcd\nefgh", "abcd\nefgh"),
            ("abcdefghijkl\nxy", "abc…l\nxy"),
        ] {
            for max_lines in [2, 3] {
                let text = StyledText::new(text);
                let layout = text.layout().clone();
                window.draw(point(px(0.), px(0.)), size(px(80.), px(100.)), |_, _| {
                    div()
                        .w_full()
                        .text_size(px(20.))
                        .text_ellipsis_middle()
                        .line_clamp(max_lines)
                        .child(text)
                });
                assert_eq!(layout.text(), expected, "clamp {max_lines}");
            }
        }
    }

    #[crate::test]
    fn text_layout_truncates_nowrap_text_with_line_clamp(cx: &mut crate::TestAppContext) {
        let window = cx.add_empty_window();
        let end = TextOverflow::Truncate("…".into());
        let start = TextOverflow::TruncateStart("…".into());
        let middle = TextOverflow::TruncateMiddle("…".into());
        // At 20px a character is 12px wide.
        for (overflow, clamps, text, expected) in [
            (&end, 1..4, "abcdefghij", "abc…"),
            (&start, 1..4, "abcdefghij", "…hij"),
            (&middle, 1..4, "abcdefghij", "ab…j"),
            (&end, 3..6, "ab\ncdefghij\nk", "ab\ncde…\nk"),
            (&start, 3..6, "ab\ncdefghij\nk", "ab\n…hij\nk"),
            // The clamp hides a hard line.
            (&start, 2..3, "a\nb\nc", "…b\nc"),
            (&start, 1..2, "a\nb\nc", "…c"),
            (&start, 2..3, "a\nbbbbbbbb\ncccccccc", "…bbb\n…ccc"),
            (&start, 2..3, "abcdefghijkl\nmnop\nqrst", "…mnop\nqrst"),
            (&start, 2..3, "abcdefghijkl\nlmnop\nqrst", "…nop\nqrst"),
            (&start, 2..3, "\nabcde\nxy", "abcde\nxy"),
            (&start, 2..3, " \r\n\t\nabc\ndefghij", "abc\n…hij"),
            (&start, 2..3, "\nabcdef\nxy", "…def\nxy"),
            (&start, 1..2, "\n", ""),
            (&start, 1..2, "text\n\nabc", "…abc"),
        ] {
            for max_lines in clamps {
                let text = StyledText::new(text);
                let layout = text.layout().clone();
                window.draw(point(px(0.), px(0.)), size(px(60.), px(100.)), |_, _| {
                    div()
                        .w_full()
                        .text_size(px(20.))
                        .whitespace_nowrap()
                        .text_overflow(overflow.clone())
                        .line_clamp(max_lines)
                        .child(text)
                });
                assert_eq!(layout.text(), expected, "clamp {max_lines}");
            }
        }
    }

    #[crate::test]
    fn wrapped_start_ellipsis_preserves_fitting_text_after_blank_lines(cx: &mut TestAppContext) {
        let window = cx.add_empty_window();
        for (source, limit, expected) in [
            ("\nabcde\nxy", 2, "abcde\nxy"),
            (" \r\n\t\nabc", 1, "abc"),
            ("\nabcdef\nxy", 2, "…cdef\nxy"),
            ("title\nabcde\nxy", 2, "…bcde\nxy"),
        ] {
            let text = StyledText::new(source);
            let layout = text.layout().clone();
            window.draw(point(px(0.), px(0.)), size(px(60.), px(100.)), |_, _| {
                div()
                    .w_full()
                    .text_size(px(20.))
                    .text_ellipsis_start()
                    .line_clamp(limit)
                    .child(text)
            });
            assert_eq!(layout.text(), expected, "{source:?}");
        }
    }

    #[crate::test]
    fn text_layout_keeps_a_clamped_row_that_fits_with_its_ellipsis(cx: &mut TestAppContext) {
        // At 20px a character is 12px wide, less half a pixel of kerning.
        let text_system = Arc::new(TestTextSystem {
            kerning: px(0.5),
            ..Default::default()
        });
        let mut cx =
            TestAppContext::build_with_text_system(cx.dispatcher.clone(), None, text_system);
        let window = cx.add_empty_window();
        let end = TextOverflow::Truncate("…".into());
        let start = TextOverflow::TruncateStart("…".into());
        let shown = [
            (WhiteSpace::Nowrap, &end, 1, "title\nbody"),
            (WhiteSpace::Nowrap, &end, 2, "a\ntitle\nbody"),
            (WhiteSpace::Normal, &end, 1, "title\nbody"),
            (WhiteSpace::Normal, &end, 2, "a\nthe title\nbody"),
            (WhiteSpace::Normal, &start, 1, "body\nthe end"),
            (WhiteSpace::Nowrap, &start, 1, "body\nthe end"),
            (WhiteSpace::Nowrap, &start, 2, "body\nfirst\nlast"),
        ]
        .map(|(white_space, overflow, max_lines, source)| {
            let text = StyledText::new(source);
            let layout = text.layout().clone();
            window.draw(point(px(0.), px(0.)), size(px(400.), px(100.)), |_, _| {
                let mut row = div()
                    .text_size(px(20.))
                    .text_overflow(overflow.clone())
                    .line_clamp(max_lines);
                row.text_style().white_space = Some(white_space);
                // The row is as wide as its text, with room left beside it.
                div().flex().child(row.child(text))
            });
            layout.text()
        });
        assert_eq!(
            shown,
            [
                "title…",
                "a\ntitle…",
                "title…",
                "a\nthe title…",
                "…the end",
                "…the end",
                "…first\nlast"
            ]
        );
        cx.quit();
    }

    #[crate::test]
    fn text_layout_preserves_run_styles_when_clamping_nowrap_text(cx: &mut crate::TestAppContext) {
        let window = cx.add_empty_window();
        let red = crate::red();
        let blue = crate::blue();
        let mut first = TextStyle::default().to_run("α\nβ".len());
        first.color = red;
        let mut second = TextStyle::default().to_run("\nγ".len());
        second.color = blue;
        let text = StyledText::new("α\nβ\nγ").with_runs(vec![first, second]);
        let layout = text.layout().clone();
        window.draw(point(px(0.), px(0.)), size(px(160.), px(100.)), |_, _| {
            div().w_full().truncate().line_clamp(2).child(text)
        });

        assert_eq!(layout.text(), "α\nβ…");
        let inner = layout.0.borrow();
        let lines = &inner.as_ref().unwrap().lines;
        assert_eq!(lines[0].decoration_runs[0].color, red);
        assert_eq!(lines[1].decoration_runs.len(), 2);
        assert_eq!(lines[1].decoration_runs[0].len as usize, "β".len());
        assert_eq!(lines[1].decoration_runs[0].color, red);
        assert_eq!(lines[1].decoration_runs[1].len as usize, "…".len());
        assert_eq!(lines[1].decoration_runs[1].color, blue);
    }

    /// Gives the "Override" family its own font, records the runs sent to shaping and
    /// moves each glyph closer to the one before it by `kerning`. Characters in the
    /// "Override" family are twice as wide.
    #[derive(Default)]
    struct TestTextSystem {
        shaped_runs: parking_lot::Mutex<Vec<(usize, FontId)>>,
        kerning: Pixels,
    }

    impl PlatformTextSystem for TestTextSystem {
        fn add_fonts(&self, _: Vec<Cow<'static, [u8]>>) -> anyhow::Result<()> {
            Ok(())
        }

        fn all_font_names(&self) -> Vec<String> {
            Vec::new()
        }

        fn font_id(&self, font: &Font) -> anyhow::Result<FontId> {
            Ok(FontId(if font.family == "Override" { 2 } else { 1 }))
        }

        fn font_metrics(&self, font_id: FontId) -> FontMetrics {
            NoopTextSystem.font_metrics(font_id)
        }

        fn typographic_bounds(
            &self,
            font_id: FontId,
            glyph_id: GlyphId,
        ) -> anyhow::Result<Bounds<f32>> {
            NoopTextSystem.typographic_bounds(font_id, glyph_id)
        }

        fn advance(&self, font_id: FontId, glyph_id: GlyphId) -> anyhow::Result<Size<f32>> {
            NoopTextSystem.advance(font_id, glyph_id)
        }

        fn glyph_for_char(&self, font_id: FontId, ch: char) -> Option<GlyphId> {
            NoopTextSystem.glyph_for_char(font_id, ch)
        }

        fn glyph_raster_bounds(
            &self,
            params: &RenderGlyphParams,
        ) -> anyhow::Result<Bounds<DevicePixels>> {
            NoopTextSystem.glyph_raster_bounds(params)
        }

        fn rasterize_glyph(
            &self,
            params: &RenderGlyphParams,
            raster_bounds: Bounds<DevicePixels>,
        ) -> anyhow::Result<(Size<DevicePixels>, Vec<u8>)> {
            NoopTextSystem.rasterize_glyph(params, raster_bounds)
        }

        fn layout_line(&self, text: &str, font_size: Pixels, runs: &[FontRun]) -> LineLayout {
            self.shaped_runs
                .lock()
                .extend(runs.iter().map(|run| (run.len, run.font_id)));
            let mut layout = NoopTextSystem.layout_line(text, font_size, runs);
            let mut run_start = 0;
            for run in runs {
                let run_range = run_start..run_start + run.len;
                run_start = run_range.end;
                if run.font_id != FontId(2) {
                    continue;
                }
                for (ix, _) in text[run_range.clone()].char_indices() {
                    let extra = font_size * 0.6;
                    layout.width += extra;
                    for glyph_run in &mut layout.runs {
                        let mut glyphs = mem::take(&mut glyph_run.glyphs).into_vec();
                        for glyph in &mut glyphs {
                            if glyph.index > run_range.start + ix {
                                glyph.position.x += extra;
                            }
                        }
                        glyph_run.glyphs = glyphs.into_iter().collect();
                    }
                }
            }
            for run in &mut layout.runs {
                layout.width -= self.kerning * run.glyphs.len().saturating_sub(1);
                run.glyphs = mem::take(&mut run.glyphs)
                    .into_iter()
                    .enumerate()
                    .map(|(ix, mut glyph)| {
                        glyph.position.x -= self.kerning * ix;
                        glyph
                    })
                    .collect();
            }
            layout
        }

        fn recommended_rendering_mode(
            &self,
            font_id: FontId,
            font_size: Pixels,
        ) -> TextRenderingMode {
            NoopTextSystem.recommended_rendering_mode(font_id, font_size)
        }
    }

    #[crate::test]
    fn font_family_overrides_apply_to_parts_of_runs(cx: &mut TestAppContext) {
        let text_system = Arc::new(TestTextSystem::default());
        let mut cx = TestAppContext::build_with_text_system(
            cx.dispatcher.clone(),
            None,
            text_system.clone(),
        );
        let window = cx.add_empty_window();
        let mut shaped_runs = |text: StyledText| {
            window.draw(point(px(0.), px(0.)), size(px(800.), px(100.)), |_, _| text);
            mem::take(&mut *text_system.shaped_runs.lock())
        };
        let family = SharedString::from("Override");
        let (base, overridden) = (FontId(1), FontId(2));

        let inside_one_run =
            StyledText::new("abcdefghijklm").with_font_family_overrides([(4..9, family.clone())]);
        assert_eq!(
            shaped_runs(inside_one_run),
            [(4, base), (5, overridden), (4, base)]
        );

        let twice_in_one_run = StyledText::new("abcdefghijklm")
            .with_font_family_overrides([(0..2, family.clone()), (4..9, family.clone())]);
        assert_eq!(
            shaped_runs(twice_in_one_run),
            [(2, overridden), (2, base), (5, overridden), (4, base)]
        );

        let across_highlights = StyledText::new("abcdefghijklm")
            .with_highlights([(0..6, HighlightStyle::color(crate::red()))])
            .with_font_family_overrides([(4..9, family)]);
        assert_eq!(
            shaped_runs(across_highlights),
            [(4, base), (2, overridden), (3, overridden), (4, base)]
        );

        cx.quit();
    }

    #[crate::test]
    fn text_layout_keeps_clamped_text_that_fits_once_shaped(cx: &mut TestAppContext) {
        // At 20px a character measured alone is 12px wide, and each one that follows
        // another in shaped text adds 10px.
        let text_system = Arc::new(TestTextSystem {
            kerning: px(2.),
            ..Default::default()
        });
        let mut cx =
            TestAppContext::build_with_text_system(cx.dispatcher.clone(), None, text_system);
        let window = cx.add_empty_window();
        let end = TextOverflow::Truncate("…".into());
        let start = TextOverflow::TruncateStart("…".into());
        let middle = TextOverflow::TruncateMiddle("…".into());
        for (overflow, source, width, expected) in [
            (end.clone(), "abcd efgh", 52., "abcd efgh"),
            (end.clone(), "abcde\nfghij", 52., "abcde\nfghij"),
            (start, "abcd efgh", 52., "abcd efgh"),
            (middle.clone(), "abcd", 44., "abcd"),
            (end, "abcd efgh ijkl", 52., "abcd ef…"),
            (middle, "abcd efgh", 52., "ab…h"),
        ] {
            let text = StyledText::new(source);
            let layout = text.layout().clone();
            window.draw(point(px(0.), px(0.)), size(px(width), px(100.)), |_, _| {
                div()
                    .w_full()
                    .text_size(px(20.))
                    .line_clamp(2)
                    .text_overflow(overflow)
                    .child(text)
            });
            assert_eq!(layout.text(), expected, "{source:?} in {width}px");
        }
        cx.quit();
    }

    #[crate::test]
    fn text_layout_truncates_in_the_fonts_of_the_runs(cx: &mut TestAppContext) {
        // At 20px a character is 12px wide in the element's font and 24px in the runs'.
        let mut cx = TestAppContext::build_with_text_system(
            cx.dispatcher.clone(),
            None,
            Arc::new(TestTextSystem::default()),
        );
        let window = cx.add_empty_window();
        let end = TextOverflow::Truncate("…".into());
        let start = TextOverflow::TruncateStart("…".into());
        let middle = TextOverflow::TruncateMiddle("…".into());
        for (overflow, rows, source, expected) in [
            (end.clone(), None, "abcdefghijkl", "ab…"),
            (start.clone(), None, "abcdefghijkl", "…kl"),
            (middle.clone(), None, "abcdefghijkl", "ab…l"),
            (end.clone(), None, "abcdef\nghijkl", "ab…\ngh…"),
            (end, Some(2), "abcdefghijkl", "abcdefg…"),
            (start, Some(2), "abcdefghijkl", "…ijkl"),
            (middle, Some(2), "abcdefghijkl", "ab…l"),
        ] {
            let text = StyledText::new(source)
                .with_font_family_overrides([(0..source.len(), "Override".into())]);
            let layout = text.layout().clone();
            window.draw(point(px(0.), px(0.)), size(px(96.), px(100.)), |_, _| {
                let container = div().w_full().text_size(px(20.)).text_overflow(overflow);
                match rows {
                    Some(rows) => container.line_clamp(rows),
                    None => container.whitespace_nowrap(),
                }
                .child(text)
            });
            assert_eq!(layout.text(), expected, "{source:?} in {rows:?} rows");
        }
        cx.quit();
    }

    #[crate::test]
    fn hard_lines_size_the_ellipsis_in_their_own_fonts(cx: &mut TestAppContext) {
        let mut cx = TestAppContext::build_with_text_system(
            cx.dispatcher.clone(),
            None,
            Arc::new(TestTextSystem::default()),
        );
        let window = cx.add_empty_window();
        for (overflow, expected) in [
            (TextOverflow::Truncate("…".into()), "abcdef…"),
            (TextOverflow::TruncateStart("…".into()), "…efghij"),
            (TextOverflow::TruncateMiddle("…".into()), "abcd…ij"),
        ] {
            for (source, wide, expected) in [
                ("abcdefghij\nX", 11..12, format!("{expected}\nX")),
                ("X\nabcdefghij", 0..1, format!("X\n{expected}")),
            ] {
                let text =
                    StyledText::new(source).with_font_family_overrides([(wide, "Override".into())]);
                let layout = text.layout().clone();
                window.draw(point(px(0.), px(0.)), size(px(90.), px(100.)), |_, _| {
                    div()
                        .w_full()
                        .text_size(px(20.))
                        .whitespace_nowrap()
                        .text_overflow(overflow.clone())
                        .child(text)
                });
                assert_eq!(layout.text(), expected.as_str(), "{source:?}");
            }
        }
        cx.quit();
    }

    #[crate::test]
    fn clamped_hard_lines_size_the_ellipsis_in_their_own_fonts(cx: &mut TestAppContext) {
        let mut cx = TestAppContext::build_with_text_system(
            cx.dispatcher.clone(),
            None,
            Arc::new(TestTextSystem::default()),
        );
        let window = cx.add_empty_window();
        for (source, wide, rows, width, expected) in [
            ("ab\nX", 0..0, 1, 25., "a…"),
            ("ab\nX", 1..2, 1, 36., "a…"),
            ("ab\nX", 1..2, 1, 35., "…"),
            ("ab\nX", 3..4, 1, 25., "a…"),
            ("X\nab\nY", 0..1, 2, 25., "X\na…"),
            ("ab\nX", 2..3, 1, 36., "a…"),
            ("éb\r\nX", 3..5, 1, 36., "é…"),
        ] {
            let text = StyledText::new(source)
                .with_font_family_overrides([(wide.clone(), "Override".into())]);
            let layout = text.layout().clone();
            window.draw(point(px(0.), px(0.)), size(px(width), px(100.)), |_, _| {
                div()
                    .w_full()
                    .text_size(px(20.))
                    .whitespace_nowrap()
                    .line_clamp(rows)
                    .text_ellipsis()
                    .child(text)
            });
            assert_eq!(layout.text(), expected, "{source:?}, {wide:?} in {width}px");
        }
        cx.quit();
    }

    #[crate::test]
    fn text_layout_maps_byte_offsets_across_hard_lines(cx: &mut TestAppContext) {
        let window = cx.add_empty_window();
        let origin = point(px(13.), px(23.));
        for source in ["AB\nWXYZ", "é\n\n β \n"] {
            let text = StyledText::new(source);
            let layout = text.layout().clone();
            window.draw(origin, size(px(160.), px(120.)), |_, _| text);

            let mut left = origin;
            let mut start = 0;
            for line in source.split('\n') {
                assert_eq!(layout.position_for_index(start), Some(left));
                assert_eq!(
                    layout.index_for_position(left - point(px(1.), px(0.))),
                    Err(start)
                );
                assert_eq!(
                    layout.index_for_position(left + point(px(150.), px(1.))),
                    Err(start + line.len())
                );
                for (offset, _) in line.char_indices() {
                    let index = start + offset;
                    let position = layout.position_for_index(index).unwrap();
                    assert_eq!(
                        layout.index_for_position(position + point(px(1.), px(1.))),
                        Ok(index)
                    );
                }
                let first = if line.is_empty() {
                    Err(start)
                } else {
                    Ok(start)
                };
                for y in [px(0.), layout.line_height() - px(1.)] {
                    assert_eq!(layout.index_for_position(left + point(px(1.), y)), first);
                }
                left.y += layout.line_height();
                start += line.len() + 1;
            }
            assert_eq!(
                layout.index_for_position(left + point(px(1.), px(0.))),
                Err(source.len())
            );
            assert_eq!(layout.position_for_index(source.len() + 1), None);
        }
    }

    #[test]
    fn wrapped_text_preserves_rtl_source_order() {
        use crate::{
            FontId, GlyphId, LineLayout, ShapedGlyph, ShapedGlyphs, ShapedRun, WrapBoundary,
        };
        use smallvec::smallvec;

        let text = "אבגדהו";
        let len = text.len();
        let glyphs = text
            .char_indices()
            .rev()
            .enumerate()
            .map(|(column, (index, _))| ShapedGlyph {
                id: GlyphId(1),
                position: point(px(column as f32 * 10.), Pixels::ZERO),
                index,
                is_emoji: false,
            })
            .collect();
        let line = WrappedLine {
            layout: Arc::new(WrappedLineLayout {
                unwrapped_layout: Arc::new(LineLayout {
                    width: px(60.),
                    runs: vec![ShapedRun {
                        font_id: FontId(0),
                        glyphs: ShapedGlyphs::from_vec(glyphs),
                    }],
                    len,
                    ..LineLayout::default()
                }),
                wrap_boundaries: smallvec![
                    WrapBoundary {
                        run_ix: 0,
                        glyph_ix: 2
                    },
                    WrapBoundary {
                        run_ix: 0,
                        glyph_ix: 4
                    },
                ],
                wrap_width: Some(px(20.)),
            }),
            text: text.into(),
            decoration_runs: SmallVec::new(),
        };
        let layout = TextLayout::default();
        layout.0.replace(Some(TextLayoutInner {
            len,
            lines: smallvec![line],
            line_height: px(20.),
            wrap_width: Some(px(20.)),
            truncate_width: None,
            elisions: None,
            size: None,
            placement: None,
        }));

        assert_eq!(layout.wrapped_text(), "אב\nגד\nהו");
    }

    #[derive(Clone, Default)]
    struct LinkView {
        source: &'static str,
        ranges: Vec<Range<usize>>,
        overflow: Option<TextOverflow>,
        line_clamp: Option<usize>,
        wrap: bool,
        layout: TextLayout,
        clicks: Rc<RefCell<Vec<usize>>>,
        hovers: Rc<RefCell<Vec<Option<usize>>>>,
    }

    impl Render for LinkView {
        fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
            let text = StyledText::new(self.source);
            self.layout = text.layout().clone();
            let clicks = self.clicks.clone();
            let hovers = self.hovers.clone();
            let container = match self.overflow.clone() {
                Some(overflow) if self.wrap => div().text_overflow(overflow),
                Some(overflow) => div().whitespace_nowrap().text_overflow(overflow),
                None => div(),
            };
            let container = if let Some(line_clamp) = self.line_clamp {
                container.line_clamp(line_clamp)
            } else {
                container
            };
            container.child(
                InteractiveText::new("links", text)
                    .on_hover(move |index, _, _, _| hovers.borrow_mut().push(index))
                    .on_click(self.ranges.clone(), move |index, _, _| {
                        clicks.borrow_mut().push(index)
                    }),
            )
        }
    }

    // Keep the sequence in one update so only explicit draws can repaint the links.
    fn with_links(cx: &mut TestAppContext, test: impl FnOnce(LinkView, &mut Window, &mut App)) {
        let (view, cx) = cx.add_window_view(|_, _| LinkView {
            source: "first and second",
            ranges: vec![0..5, 10..16],
            ..Default::default()
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            test(view.read(cx).clone(), window, cx);
        });
    }

    impl LinkView {
        fn at(&self, index: usize) -> Point<Pixels> {
            self.layout.position_for_index(index).unwrap() + point(px(1.), px(1.))
        }
    }

    fn down(window: &mut Window, cx: &mut App, position: Point<Pixels>, button: MouseButton) {
        window.dispatch_event(
            MouseDownEvent {
                position,
                button,
                click_count: 1,
                ..Default::default()
            }
            .to_platform_input(),
            cx,
        );
    }

    fn up(window: &mut Window, cx: &mut App, position: Point<Pixels>, button: MouseButton) {
        window.dispatch_event(
            MouseUpEvent {
                position,
                button,
                click_count: 1,
                ..Default::default()
            }
            .to_platform_input(),
            cx,
        );
    }

    #[crate::test]
    fn interactive_text_hover_ends_when_the_text_moves_away(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| LinkView {
            source: "first and second",
            ..Default::default()
        });
        let position = view.read_with(cx, |view, _| view.at(1));
        cx.simulate_mouse_move(position, None, Default::default());
        assert_eq!(
            *view.read_with(cx, |view, _| view.hovers.clone()).borrow(),
            [Some(1)]
        );

        // Nothing moves the pointer, as when streamed content pushes the text away.
        view.update(cx, |view, cx| {
            view.source = "";
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(
            *view.read_with(cx, |view, _| view.hovers.clone()).borrow(),
            [Some(1), None]
        );
    }

    #[crate::test]
    fn interactive_text_tooltip_does_not_stay_where_the_text_was(cx: &mut TestAppContext) {
        use crate::{AppContext as _, InteractiveElement as _};
        use std::time::Duration;

        struct Tooltip;

        impl Render for Tooltip {
            fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
                div().size(px(20.)).debug_selector(|| "tooltip".into())
            }
        }

        #[derive(Default)]
        struct View {
            top: Pixels,
            layout: TextLayout,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
                let text = StyledText::new("some text");
                self.layout = text.layout().clone();
                div().pt(self.top).child(
                    InteractiveText::new("text", text)
                        .tooltip(|_, _, cx| Some(cx.new(|_| Tooltip).into())),
                )
            }
        }

        let (view, cx) = cx.add_window_view(|_, _| View::default());
        let position = view.read_with(cx, |view, _| {
            view.layout.position_for_index(1).unwrap() + point(px(1.), px(1.))
        });
        let move_text = |view: &crate::Entity<View>, cx: &mut crate::VisualTestContext, top| {
            view.update(cx, |view, cx| {
                view.top = top;
                cx.notify();
            });
            cx.run_until_parked();
        };
        let wait = |cx: &mut crate::VisualTestContext| {
            cx.executor().advance_clock(Duration::from_millis(500));
            cx.run_until_parked();
        };

        // The text moves before the tooltip is due.
        cx.simulate_mouse_move(position, None, Default::default());
        move_text(&view, cx, px(200.));
        wait(cx);
        assert!(cx.debug_bounds("tooltip").is_none());

        // The text moves while the tooltip is visible.
        move_text(&view, cx, px(0.));
        cx.simulate_mouse_move(position, None, Default::default());
        wait(cx);
        assert!(cx.debug_bounds("tooltip").is_some());
        move_text(&view, cx, px(200.));
        assert!(cx.debug_bounds("tooltip").is_none());
    }

    #[crate::test]
    fn interactive_text_tooltip_is_not_shown_over_an_element_that_covers_it(
        cx: &mut TestAppContext,
    ) {
        use crate::{AppContext as _, InteractiveElement as _, prelude::FluentBuilder as _};
        use std::time::Duration;

        struct Tooltip;

        impl Render for Tooltip {
            fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
                div().size(px(20.)).debug_selector(|| "tooltip".into())
            }
        }

        #[derive(Default)]
        struct View {
            menu_open: bool,
            layout: TextLayout,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
                let text = StyledText::new("some text");
                self.layout = text.layout().clone();
                div()
                    .size_full()
                    .child(
                        InteractiveText::new("text", text)
                            .tooltip(|_, _, cx| Some(cx.new(|_| Tooltip).into())),
                    )
                    .when(self.menu_open, |this| {
                        this.child(crate::deferred(
                            div().absolute().top_0().size(px(100.)).occlude(),
                        ))
                    })
            }
        }

        let (view, cx) = cx.add_window_view(|_, _| View::default());
        let position = view.read_with(cx, |view, _| {
            view.layout.position_for_index(1).unwrap() + point(px(1.), px(1.))
        });
        let set_menu_open = |cx: &mut crate::VisualTestContext, menu_open| {
            view.update(cx, |view, cx| {
                view.menu_open = menu_open;
                cx.notify();
            });
            cx.run_until_parked();
        };
        let wait = |cx: &mut crate::VisualTestContext| {
            cx.executor().advance_clock(Duration::from_millis(500));
            cx.run_until_parked();
        };

        cx.simulate_mouse_move(position, None, Default::default());
        wait(cx);
        assert!(cx.debug_bounds("tooltip").is_some());
        set_menu_open(cx, true);
        assert!(cx.debug_bounds("tooltip").is_none(), "kept over the menu");

        set_menu_open(cx, false);
        cx.simulate_mouse_move(position + point(px(1.), px(0.)), None, Default::default());
        set_menu_open(cx, true);
        wait(cx);
        assert!(cx.debug_bounds("tooltip").is_none(), "shown over the menu");
    }

    #[crate::test]
    fn interactive_text_tooltip_hides_after_a_key_press(cx: &mut TestAppContext) {
        use crate::{AppContext as _, InteractiveElement as _};
        use std::time::Duration;

        struct View;

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
                InteractiveText::new("text", StyledText::new("some text"))
                    .tooltip(|_, _, cx| Some(cx.new(|_| Tooltip).into()))
            }
        }

        struct Tooltip;

        impl Render for Tooltip {
            fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
                div().size(px(20.)).debug_selector(|| "tooltip".into())
            }
        }

        let (_, cx) = cx.add_window_view(|_, _| View);
        let wait = |cx: &mut crate::VisualTestContext| {
            cx.executor().advance_clock(Duration::from_millis(500));
            cx.run_until_parked();
        };

        cx.simulate_mouse_move(point(px(2.), px(2.)), None, Default::default());
        wait(cx);
        assert!(cx.debug_bounds("tooltip").is_some());
        cx.simulate_keystrokes("a");
        let kept = cx.debug_bounds("tooltip").is_some();

        cx.simulate_mouse_move(point(px(3.), px(2.)), None, Default::default());
        cx.simulate_keystrokes("a");
        wait(cx);
        let shown = cx.debug_bounds("tooltip").is_some();
        assert_eq!((kept, shown), (false, false));
    }

    #[crate::test]
    fn interactive_text_tooltip_stops_at_the_snapped_border(cx: &mut TestAppContext) {
        use crate::{AppContext as _, InteractiveElement as _};
        use std::time::Duration;

        struct Tooltip;

        impl Render for Tooltip {
            fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
                div().size(px(20.)).debug_selector(|| "tooltip".into())
            }
        }

        struct View {
            width: Pixels,
            layout: TextLayout,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
                let text = StyledText::new("some text that continues past the border");
                self.layout = text.layout().clone();
                div().pl(px(21. / 1.25)).child(
                    div()
                        .relative()
                        .w(self.width)
                        .h(px(50.))
                        .overflow_hidden()
                        .border_r(px(1. / 1.25))
                        .border_color(crate::white())
                        .child(
                            div().absolute().top_0().left_0().w(px(200.)).child(
                                InteractiveText::new("text", text)
                                    .tooltip(|_, _, cx| Some(cx.new(|_| Tooltip).into())),
                            ),
                        ),
                )
            }
        }

        let wait = |cx: &mut crate::VisualTestContext| {
            cx.executor().advance_clock(Duration::from_millis(500));
            cx.run_until_parked();
        };
        let visible = [false, true].map(|show_before_resize| {
            let (view, cx) = cx.add_window_view(|_, _| View {
                width: px((104. - 21.) / 1.25),
                layout: TextLayout::default(),
            });
            cx.update(|window, cx| {
                window.set_scale_factor(1.25);
                window.draw(cx).clear(cx);
            });
            let position = view.read_with(cx, |view, _| {
                let bounds = view.layout.bounds();
                assert_eq!(bounds.left(), px(21. / 1.25));
                let position = point(px(102. / 1.25), bounds.top() + px(1.));
                assert!(view.layout.source_index_for_position(position).is_some());
                position
            });
            cx.simulate_mouse_move(position, None, Default::default());
            if show_before_resize {
                wait(cx);
                assert!(cx.debug_bounds("tooltip").is_some());
            }

            view.update(cx, |view, cx| {
                view.width = px((103. - 21.) / 1.25);
                cx.notify();
            });
            cx.run_until_parked();
            if !show_before_resize {
                wait(cx);
            }

            cx.debug_bounds("tooltip").is_some()
        });
        assert_eq!(visible, [false, false]);
    }

    #[crate::test]
    fn interactive_text_click_spans_wrapped_and_hard_lines(cx: &mut TestAppContext) {
        let source = "é start middle\nβend";
        let start = "é ".len();
        let (view, cx) = cx.add_window_view(|_, _| LinkView {
            source,
            ranges: vec![0.."é".len(), start..source.len()],
            ..Default::default()
        });
        let before = view.read_with(cx, |links, _| links.clone());
        let middle = source.find("dd").unwrap();
        assert_eq!(before.at(start).y, before.at(middle).y);
        cx.simulate_mouse_down(before.at(start), MouseButton::Left, Default::default());
        cx.simulate_resize(size(px(80.), px(200.)));
        cx.run_until_parked();
        let after = view.read_with(cx, |links, _| links.clone());
        let end = source.find("end").unwrap();
        assert!(after.at(start).y < after.at(middle).y);
        assert!(after.at(middle).y < after.at(end).y);
        cx.simulate_mouse_up(after.at(middle), MouseButton::Left, Default::default());
        assert_eq!(*after.clicks.borrow(), [1]);
        cx.simulate_mouse_down(after.at(middle), MouseButton::Left, Default::default());
        cx.simulate_mouse_up(after.at(end), MouseButton::Left, Default::default());
        assert_eq!(*after.clicks.borrow(), [1, 1]);
    }

    #[crate::test]
    fn interactive_text_maps_truncated_text_to_its_source(cx: &mut TestAppContext) {
        let source = "first and some more words before second";
        let second = source.find("second").unwrap();
        for (overflow, first_visible) in [
            (TextOverflow::TruncateStart("…".into()), false),
            (TextOverflow::TruncateMiddle("…".into()), true),
        ] {
            let (view, cx) = cx.add_window_view(|_, _| LinkView {
                source,
                ranges: vec![0..5, second..source.len()],
                overflow: Some(overflow),
                ..Default::default()
            });
            cx.simulate_resize(size(px(200.), px(100.)));
            cx.run_until_parked();
            let links = view.read_with(cx, |links, _| links.clone());
            let shown = links.layout.text();
            assert!(shown.contains('…') && shown.ends_with("second"), "{shown}");

            let link = links.at(shown.find("second").unwrap() + 1);
            cx.simulate_mouse_move(link, None, Default::default());
            assert_eq!(*links.hovers.borrow(), [Some(second + 1)], "{shown}");
            cx.simulate_click(link, Default::default());
            assert_eq!(*links.clicks.borrow(), [1], "{shown}");

            cx.simulate_click(links.at(0), Default::default());
            let expected: &[_] = if first_visible { &[1, 0] } else { &[1] };
            assert_eq!(*links.clicks.borrow(), expected, "{shown}");
        }
    }

    #[crate::test]
    fn interactive_text_uses_the_actual_middle_cut_between_matching_ellipses(
        cx: &mut TestAppContext,
    ) {
        let source = "abc…first link…xy";
        let cut = "abc…".len();
        let second = source.rfind('…').unwrap();
        let (view, cx) = cx.add_window_view(|_, _| LinkView {
            source,
            ranges: vec![cut..second, second..source.len()],
            overflow: Some(TextOverflow::TruncateMiddle("…".into())),
            ..Default::default()
        });
        cx.simulate_resize(size(px(70.), px(100.)));
        cx.run_until_parked();
        let links = view.read_with(cx, |links, _| links.clone());
        assert_eq!(links.layout.text(), "abc……xy");

        let ellipsis = links.at(cut);
        cx.simulate_mouse_move(ellipsis, None, Default::default());
        cx.simulate_click(ellipsis, Default::default());
        assert_eq!(*links.clicks.borrow(), [0]);
        assert_eq!(*links.hovers.borrow(), [Some(cut)]);
    }

    #[crate::test]
    fn interactive_text_keeps_links_on_both_sides_of_an_empty_middle_affix(
        cx: &mut TestAppContext,
    ) {
        let source = "README → README";
        let second = source.rfind("README").unwrap();
        let (view, cx) = cx.add_window_view(|_, _| LinkView {
            source,
            ranges: vec![0.."README".len(), second..source.len()],
            overflow: Some(TextOverflow::TruncateMiddle("".into())),
            ..Default::default()
        });
        cx.simulate_resize(size(px(60.), px(100.)));
        cx.run_until_parked();
        let links = view.read_with(cx, |links, _| links.clone());
        assert_eq!(links.layout.text(), "README");

        cx.simulate_click(links.at(0), Default::default());
        cx.simulate_click(links.at(5), Default::default());
        assert_eq!(*links.clicks.borrow(), [0, 1]);
    }

    #[crate::test]
    fn interactive_text_maps_text_around_an_affix_that_repeats_it(cx: &mut TestAppContext) {
        let source = "first. and some more words before second";
        let second = source.find("second").unwrap();
        let (view, cx) = cx.add_window_view(|_, _| LinkView {
            source,
            ranges: vec![0..5, second..source.len()],
            overflow: Some(TextOverflow::TruncateMiddle("...".into())),
            ..Default::default()
        });
        cx.simulate_resize(size(px(120.), px(100.)));
        cx.run_until_parked();
        let links = view.read_with(cx, |links, _| links.clone());
        assert_eq!(links.layout.text(), "first....ond");

        let link = links.at("first....o".len());
        cx.simulate_mouse_move(link, None, Default::default());
        cx.simulate_click(link, Default::default());
        assert_eq!(*links.hovers.borrow(), [Some(source.len() - 2)]);
        assert_eq!(*links.clicks.borrow(), [1]);
    }

    #[crate::test]
    fn interactive_text_maps_each_truncated_line_to_its_source(cx: &mut TestAppContext) {
        let source = "first and some more words\nplain\nαβγ words before second";
        let second = source.find("second").unwrap();
        for overflow in [
            TextOverflow::TruncateStart("…".into()),
            TextOverflow::TruncateMiddle("…".into()),
        ] {
            let (view, cx) = cx.add_window_view(|_, _| LinkView {
                source,
                ranges: vec![0..5, second..source.len()],
                overflow: Some(overflow),
                ..Default::default()
            });
            cx.simulate_resize(size(px(150.), px(100.)));
            cx.run_until_parked();
            let links = view.read_with(cx, |links, _| links.clone());
            let shown = links.layout.text();
            assert_eq!(shown.matches('…').count(), 2, "{shown}");

            for word in ["ds\n", "plain", "nd"] {
                let position = links.at(shown.rfind(word).unwrap());
                cx.simulate_mouse_move(position, None, Default::default());
                let expected = source.rfind(word);
                assert_eq!(links.hovers.borrow().last(), Some(&expected), "{shown}");
            }
            cx.simulate_click(links.at(shown.len() - 1), Default::default());
            assert_eq!(*links.clicks.borrow(), [1], "{shown}");
        }
    }

    #[crate::test]
    fn interactive_text_keeps_links_on_the_last_nowrap_lines(cx: &mut TestAppContext) {
        for (source, prefix) in [
            ("αβγ\nfirst\nlong line ending in second", "…first\n…"),
            ("\u{2003}\r\nfirst\nlong line ending in second", "first\n…"),
            (
                "\nlong line ending in first\nlong line ending in second",
                "…",
            ),
        ] {
            let first = source.find("first").unwrap();
            let second = source.find("second").unwrap();
            let (view, cx) = cx.add_window_view(|_, _| LinkView {
                source,
                ranges: vec![first..first + 5, second..source.len()],
                overflow: Some(TextOverflow::TruncateStart("…".into())),
                line_clamp: Some(2),
                ..Default::default()
            });
            cx.simulate_resize(size(px(120.), px(100.)));
            cx.run_until_parked();
            let links = view.read_with(cx, |links, _| links.clone());
            let shown = links.layout.text();
            assert!(
                shown.starts_with(prefix) && shown.ends_with("second"),
                "{shown}"
            );
            for word in ["first", "second"] {
                let position = links.at(shown.find(word).unwrap());
                cx.simulate_mouse_move(position, None, Default::default());
                assert_eq!(links.hovers.borrow().last(), Some(&source.find(word)));
                cx.simulate_click(position, Default::default());
            }
            assert_eq!(*links.clicks.borrow(), [0, 1]);
        }
    }

    #[crate::test]
    fn wrapped_start_ellipsis_maps_links_past_a_blank_prefix(cx: &mut TestAppContext) {
        let source = "\u{2003}\r\nfirst\nsecond";
        let first = source.find("first").expect("first link in the source");
        let second = source.find("second").expect("second link in the source");
        let (view, cx) = cx.add_window_view(|_, _| LinkView {
            source,
            ranges: vec![first..first + 5, second..source.len()],
            overflow: Some(TextOverflow::TruncateStart("…".into())),
            line_clamp: Some(2),
            wrap: true,
            ..Default::default()
        });
        cx.simulate_resize(size(px(120.), px(100.)));
        cx.run_until_parked();
        let links = view.read_with(cx, |links, _| links.clone());
        let shown = links.layout.text();
        assert_eq!(shown, "first\nsecond");
        for word in ["first", "second"] {
            let position = links.at(shown.find(word).expect("visible link text"));
            cx.simulate_mouse_move(position, None, Default::default());
            assert_eq!(links.hovers.borrow().last(), Some(&source.find(word)));
            cx.simulate_click(position, Default::default());
        }
        assert_eq!(*links.clicks.borrow(), [0, 1]);
    }

    #[crate::test]
    fn interactive_text_maps_links_after_end_truncation(cx: &mut TestAppContext) {
        let source = "first... αβγ and some extra words\nésecond... 中間 and a lot of text\nthird";
        let second = source.find("ésecond").unwrap();
        let third = source.find("third").unwrap();
        for affix in ["...", "", "...\n"] {
            let (view, cx) = cx.add_window_view(|_, _| LinkView {
                source,
                ranges: vec![0..second - 1, second..third - 1, third..source.len()],
                overflow: Some(TextOverflow::Truncate(affix.into())),
                ..Default::default()
            });
            cx.simulate_resize(size(px(160.), px(150.)));
            cx.run_until_parked();
            let links = view.read_with(cx, |links, _| links.clone());
            let shown = links.layout.text();
            let shown_lines: Vec<_> = shown.split('\n').filter(|line| !line.is_empty()).collect();
            let visible_affix = affix.trim_end_matches('\n');
            assert_eq!(shown_lines.len(), 3, "{shown}");
            assert!(shown_lines[0].starts_with("first...") && shown_lines[0].len() < second - 1);
            assert!(
                shown_lines[1].starts_with("ésecond...")
                    && shown_lines[1].len() < third - second - 1
            );
            assert!(
                shown_lines[0].ends_with(visible_affix) && shown_lines[1].ends_with(visible_affix)
            );
            assert_eq!(shown_lines[2], "third");

            for (range_index, word) in ["first", "second", "third"].into_iter().enumerate() {
                let position = links.at(shown.find(word).unwrap() + 1);
                cx.simulate_click(position, Default::default());
                assert_eq!(links.clicks.borrow().last(), Some(&range_index), "{shown}");
                cx.simulate_mouse_move(position, None, Default::default());
                let source_index = source.find(word).unwrap() + 1;
                assert_eq!(
                    links.hovers.borrow().last(),
                    Some(&Some(source_index)),
                    "{shown}"
                );
            }

            if !visible_affix.is_empty() {
                let offset = shown_lines[1].len() - visible_affix.len();
                let affix_start = shown.find("ésecond").unwrap() + offset;
                for dot in 0..visible_affix.len() {
                    cx.simulate_mouse_move(links.at(affix_start + dot), None, Default::default());
                    assert_eq!(
                        links.hovers.borrow().last(),
                        Some(&Some(second + offset)),
                        "{shown}, точка {dot}"
                    );
                }
            }
        }
    }

    #[crate::test]
    fn interactive_text_maps_every_end_affix_character_to_the_cut(cx: &mut TestAppContext) {
        for (source, wrap, line_clamp, width, affix, shown, cut) in [
            ("abcdefghi", false, None, 60., "...", "abc...", Some(3)),
            (
                "abcdefghi jkl",
                true,
                Some(1),
                60.,
                "...",
                "abc...",
                Some(3),
            ),
            ("abc\nβ", false, Some(1), 100., "...", "abc...", Some(3)),
            ("a!\n🦀z", true, Some(2), 25., "…", "a!\n…", Some(3)),
            ("a!\r\n🦀zzz", true, Some(2), 33., "..", "a!\r\n..", Some(4)),
            ("a\n🦀z", true, Some(2), 15., "…", "a\n…", Some(2)),
            ("abc...\n \n", false, Some(1), 100., "...", "abc...", None),
            ("abc...\n \n", true, Some(1), 100., "...", "abc...", None),
            ("abc...", false, None, 100., "...", "abc...", None),
            (
                "abc\nxyzβwvu",
                false,
                None,
                60.,
                "...",
                "abc\nxyz...",
                Some(7),
            ),
            ("x\nabcdef", false, None, 50., "é.", "x\nabcé.", Some(5)),
            (
                "βbcdefghi\nxyzβwvu\nz",
                false,
                Some(2),
                60.,
                "...",
                "βbc...\nxyz...",
                Some(14),
            ),
        ] {
            let (view, cx) = cx.add_window_view(|_, _| LinkView {
                source,
                ranges: (0..source.len()).map(|index| index..index + 1).collect(),
                overflow: Some(TextOverflow::Truncate(affix.into())),
                line_clamp,
                wrap,
                ..Default::default()
            });
            cx.simulate_resize(size(px(width), px(100.)));
            cx.run_until_parked();
            let links = view.read_with(cx, |links, _| links.clone());
            assert_eq!(
                links.layout.text(),
                shown,
                "{source:?}, {wrap}, {line_clamp:?}"
            );
            for (offset, _) in affix.char_indices() {
                let index = shown.len() - affix.len() + offset;
                let position = links.at(index);
                let expected = cut.unwrap_or(index);
                cx.simulate_mouse_move(position, None, Default::default());
                assert_eq!(
                    links.hovers.borrow().last(),
                    Some(&Some(expected)),
                    "{source:?}, {index}"
                );
                cx.simulate_click(position, Default::default());
                assert_eq!(
                    links.clicks.borrow_mut().pop(),
                    Some(expected),
                    "{source:?}, {index}"
                );
            }
        }
    }

    #[crate::test]
    fn interactive_text_reports_hover_exit_and_reentry(cx: &mut TestAppContext) {
        with_links(cx, |links, window, cx| {
            let inside = links.at(3);
            let outside = point(inside.x, links.layout.bounds().bottom() + px(1.));
            window.dispatch_mouse_move(links.at(1), cx);
            window.dispatch_mouse_move(inside, cx);
            window.draw(cx).clear(cx);
            window.dispatch_mouse_move(inside + point(px(0.), px(1.)), cx);
            window.dispatch_mouse_move(outside, cx);
            window.dispatch_mouse_move(outside, cx);
            window.dispatch_mouse_move(inside, cx);
            assert_eq!(*links.hovers.borrow(), [Some(1), Some(3), None, Some(3)]);
        });
    }

    #[crate::test]
    fn interactive_text_hover_ends_when_the_next_element_stops_propagation(
        cx: &mut TestAppContext,
    ) {
        use crate::{AppContext as _, InteractiveElement as _};

        struct Page(crate::Entity<LinkView>);

        impl Render for Page {
            fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
                div().child(self.0.clone()).child(
                    div()
                        .debug_selector(|| "next".into())
                        .size(px(20.))
                        .on_mouse_move(|_, _, cx| cx.stop_propagation()),
                )
            }
        }

        let links = cx.new(|_| LinkView {
            source: "first and second",
            ranges: vec![0..5, 10..16],
            ..Default::default()
        });
        let (_, cx) = cx.add_window_view(|_, _| Page(links.clone()));
        let links = links.read_with(cx, |links, _| links.clone());
        let inside = links.at(3);
        let next = cx.debug_bounds("next").unwrap().center();
        cx.simulate_mouse_move(inside, None, Default::default());
        assert_eq!(*links.hovers.borrow(), [Some(3)]);
        cx.simulate_mouse_move(next, None, Default::default());
        assert_eq!(*links.hovers.borrow(), [Some(3), None]);
    }

    #[crate::test]
    fn interactive_text_clears_hover_when_another_element_consumes_window_exit(
        cx: &mut TestAppContext,
    ) {
        use crate::AppContext as _;

        struct Page(crate::Entity<LinkView>);

        impl Render for Page {
            fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
                div().child(self.0.clone()).child(
                    crate::canvas(
                        |_, _, _| {},
                        |_, _, window, _| {
                            window.on_mouse_event(|_: &MouseExitEvent, phase, _, cx| {
                                if phase == DispatchPhase::Bubble {
                                    cx.stop_propagation();
                                }
                            });
                        },
                    )
                    .size(px(20.)),
                )
            }
        }

        let links = cx.new(|_| LinkView {
            source: "first and second",
            ranges: vec![0..5, 10..16],
            ..Default::default()
        });
        let (_, cx) = cx.add_window_view(|_, _| Page(links.clone()));
        let links = links.read_with(cx, |links, _| links.clone());
        let inside = links.at(3);
        cx.simulate_mouse_move(inside, None, Default::default());
        cx.simulate_event(MouseExitEvent {
            position: point(px(-1.), inside.y),
            ..Default::default()
        });
        cx.simulate_mouse_move(inside, None, Default::default());
        assert_eq!(*links.hovers.borrow(), [Some(3), None, Some(3)]);
    }

    #[crate::test]
    fn interactive_text_link_cursor_follows_the_pointer_after_scrolling(cx: &mut TestAppContext) {
        use crate::{
            AppContext as _, CursorStyle, InteractiveElement as _, ScrollDelta, ScrollEvent,
            StatefulInteractiveElement as _,
        };

        struct Page(crate::Entity<LinkView>);

        impl Render for Page {
            fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
                div()
                    .id("page")
                    .size(px(300.))
                    .overflow_y_scroll()
                    .child(div().h(px(100.)))
                    .child(self.0.clone())
                    .child(div().h(px(500.)))
            }
        }

        let links = cx.new(|_| LinkView {
            source: "first and second",
            ranges: vec![0..5, 10..16],
            ..Default::default()
        });
        let (_, cx) = cx.add_window_view(|_, _| Page(links.clone()));
        let scroll_by = |y, position, cx: &mut crate::VisualTestContext| {
            cx.simulate_event(ScrollEvent {
                position,
                delta: ScrollDelta::Pixels(point(px(0.), px(y))),
                ..Default::default()
            })
        };
        let cursor = |cx: &mut crate::VisualTestContext| {
            cx.update(|window, _| window.rendered_frame.cursor_style(window))
        };
        let link = |cx: &mut crate::VisualTestContext| links.read_with(cx, |links, _| links.at(1));

        // The link moves under the still pointer.
        let position = link(cx) - point(px(0.), px(100.));
        cx.simulate_mouse_move(position, None, Default::default());
        assert_eq!(cursor(cx), None);
        scroll_by(-100., position, cx);
        assert_eq!(cursor(cx), Some(CursorStyle::PointingHand));

        // The rest of the line belongs to the text, but not to the link.
        let after_text = point(px(290.), position.y);
        cx.simulate_mouse_move(after_text, None, Default::default());
        assert_eq!(cursor(cx), None);

        // The link moves away from the still pointer, which then follows it.
        cx.simulate_mouse_move(position, None, Default::default());
        assert_eq!(cursor(cx), Some(CursorStyle::PointingHand));
        scroll_by(100., position, cx);
        assert_eq!(cursor(cx), None);
        let position = link(cx);
        cx.simulate_mouse_move(position, None, Default::default());
        assert_eq!(cursor(cx), Some(CursorStyle::PointingHand));
    }

    #[crate::test]
    fn interactive_text_tooltip_changes_with_the_hovered_character(cx: &mut TestAppContext) {
        type DrawnTips = Rc<RefCell<Vec<(&'static str, Point<Pixels>)>>>;

        struct Tip {
            text: &'static str,
            drawn: DrawnTips,
        }

        impl Render for Tip {
            fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
                let text = self.text;
                let drawn = self.drawn.clone();
                crate::canvas(
                    move |bounds, _, _| drawn.borrow_mut().push((text, bounds.origin)),
                    |_, _, _, _| {},
                )
                .size(px(8.))
            }
        }

        #[derive(Default)]
        struct TooltipView {
            layout: TextLayout,
            drawn: DrawnTips,
        }

        impl Render for TooltipView {
            fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
                let text = StyledText::new("first and second");
                self.layout = text.layout().clone();
                let drawn = self.drawn.clone();
                div().child(
                    InteractiveText::new("links", text).tooltip(move |index, _, cx| {
                        let text = match index {
                            0..5 => "first tip",
                            10..16 => "second tip",
                            _ => return None,
                        };
                        let drawn = drawn.clone();
                        Some(cx.new(|_| Tip { text, drawn }).into())
                    }),
                )
            }
        }

        let (view, cx) = cx.add_window_view(|_, _| TooltipView::default());
        let (layout, drawn) =
            view.read_with(cx, |view, _| (view.layout.clone(), view.drawn.clone()));
        let at = |index| layout.position_for_index(index).unwrap() + point(px(1.), px(1.));
        let hover = |index, cx: &mut crate::VisualTestContext| {
            cx.simulate_mouse_move(at(index), None, Default::default());
            drawn.take();
            cx.update(|window, cx| window.draw(cx).clear(cx));
            drawn.take()
        };
        let wait = |cx: &mut crate::VisualTestContext| {
            cx.executor()
                .advance_clock(std::time::Duration::from_millis(500));
            cx.run_until_parked();
        };

        assert_eq!(hover(1, cx), []);
        wait(cx);
        let [("first tip", origin)] = hover(1, cx)[..] else {
            panic!("the first tip should be shown");
        };
        assert_eq!(hover(3, cx), [("first tip", origin)]);
        assert_eq!(hover(12, cx), [("second tip", origin)]);

        assert_eq!(hover(7, cx), []);
        wait(cx);
        assert_eq!(hover(7, cx), []);
        assert_eq!(hover(12, cx), []);
        wait(cx);
        assert!(matches!(hover(12, cx)[..], [("second tip", _)]));
    }

    #[crate::test]
    fn interactive_text_tooltip_changes_when_the_text_moves(cx: &mut TestAppContext) {
        check_tooltip_after_text_replacement(cx, "aaaaaaaa\ncccc", 9);
    }

    #[crate::test]
    fn interactive_text_tooltip_replacement_at_the_same_byte_index(cx: &mut TestAppContext) {
        check_tooltip_after_text_replacement(cx, "aaaa\ncccc", 5);
    }

    fn check_tooltip_after_text_replacement(
        cx: &mut TestAppContext,
        replacement: &'static str,
        expected_index: usize,
    ) {
        type DrawnTips = Rc<RefCell<Vec<char>>>;

        struct Tip {
            character: char,
            drawn: DrawnTips,
        }

        impl Render for Tip {
            fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
                self.drawn.borrow_mut().push(self.character);
                div().size(px(8.))
            }
        }

        struct TooltipView {
            source: &'static str,
            builds: Rc<Cell<usize>>,
            layout: TextLayout,
            drawn: DrawnTips,
        }

        impl Render for TooltipView {
            fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
                let source = self.source;
                let builds = self.builds.clone();
                let text = StyledText::new(source);
                self.layout = text.layout().clone();
                let drawn = self.drawn.clone();
                div().child(
                    InteractiveText::new("links", text).tooltip(move |index, _, cx| {
                        let character = source.get(index..)?.chars().next()?;
                        builds.set(builds.get() + 1);
                        let drawn = drawn.clone();
                        Some(cx.new(|_| Tip { character, drawn }).into())
                    }),
                )
            }
        }

        let (view, cx) = cx.add_window_view(|_, _| TooltipView {
            source: "aaaa\nbbbb",
            builds: Rc::default(),
            layout: TextLayout::default(),
            drawn: DrawnTips::default(),
        });
        let (layout, drawn) =
            view.read_with(cx, |view, _| (view.layout.clone(), view.drawn.clone()));
        let pointer = layout.position_for_index(5).unwrap() + point(px(1.), px(1.));
        assert_eq!(layout.source_index_for_position(pointer), Some(5));
        cx.simulate_mouse_move(pointer, None, Default::default());
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(500));
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(drawn.take().last(), Some(&'b'));

        let builds = view.read_with(cx, |view, _| view.builds.clone());
        let initial_builds = builds.get();
        view.update(cx, |view, cx| {
            view.source = replacement;
            cx.notify();
        });
        cx.run_until_parked();
        drawn.take();
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });
        assert_eq!(
            view.read_with(cx, |view, _| view.layout.source_index_for_position(pointer)),
            Some(expected_index)
        );
        assert_eq!(drawn.take(), ['c']);
        assert_eq!(builds.get(), initial_builds + 1);

        // A fresh builder for unchanged content must not replace the visible tooltip.
        view.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(builds.get(), initial_builds + 1);
    }

    #[crate::test]
    fn interactive_text_reports_hover_exit_when_pointer_leaves_window(cx: &mut TestAppContext) {
        with_links(cx, |links, window, cx| {
            let inside = links.at(3);
            let exit = MouseExitEvent {
                position: point(px(-1.), inside.y),
                ..Default::default()
            };
            window.dispatch_mouse_move(inside, cx);
            window.dispatch_event(exit.clone().to_platform_input(), cx);
            window.draw(cx).clear(cx);
            window.dispatch_event(exit.to_platform_input(), cx);
            assert_eq!(*links.hovers.borrow(), [Some(3), None]);

            window.dispatch_mouse_move(inside, cx);
            assert_eq!(*links.hovers.borrow(), [Some(3), None, Some(3)]);
        });
    }

    #[crate::test]
    fn interactive_text_clicks_with_and_without_repaint(cx: &mut TestAppContext) {
        with_links(cx, |links, window, cx| {
            down(window, cx, links.at(1), MouseButton::Left);
            up(window, cx, links.at(3), MouseButton::Left);
            assert_eq!(*links.clicks.borrow(), [0]);

            down(window, cx, links.at(11), MouseButton::Left);
            up(window, cx, links.at(11), MouseButton::Left);
            assert_eq!(*links.clicks.borrow(), [0, 1]);

            down(window, cx, links.at(1), MouseButton::Left);
            window.draw(cx).clear(cx);
            up(window, cx, links.at(1), MouseButton::Left);
            assert_eq!(*links.clicks.borrow(), [0, 1, 0]);
        });
    }

    #[crate::test]
    fn dragging_a_row_by_its_link_does_not_open_the_link(cx: &mut TestAppContext) {
        use crate::{AppContext as _, InteractiveElement as _, StatefulInteractiveElement as _};

        struct Row(crate::Entity<LinkView>);

        impl Render for Row {
            fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
                div()
                    .id("row")
                    .on_drag((), |_, _, _, cx| cx.new(|_| crate::Empty))
                    .child(self.0.clone())
            }
        }

        let links = cx.new(|_| LinkView {
            source: "first and second",
            ranges: vec![0..5, 10..16],
            ..Default::default()
        });
        let (_, cx) = cx.add_window_view(|_, _| Row(links.clone()));
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            let links = links.read(cx).clone();
            let start = links.at(1);
            let end = links.at(3);
            for repaint in [true, false] {
                down(window, cx, start, MouseButton::Left);
                window.dispatch_event(
                    MouseMoveEvent {
                        position: end,
                        pressed_button: Some(MouseButton::Left),
                        ..Default::default()
                    }
                    .to_platform_input(),
                    cx,
                );
                assert!(cx.has_active_drag());
                if repaint {
                    window.draw(cx).clear(cx);
                }
                up(window, cx, end, MouseButton::Left);
                assert!(!cx.has_active_drag());
                assert!(links.clicks.borrow().is_empty(), "repaint: {repaint}");
                window.draw(cx).clear(cx);
            }
            down(window, cx, start, MouseButton::Left);
            up(window, cx, start, MouseButton::Left);
            assert_eq!(*links.clicks.borrow(), [0]);
        });
    }

    #[crate::test]
    fn interactive_text_release_away_from_link_cancels_press(cx: &mut TestAppContext) {
        with_links(cx, |links, window, cx| {
            let first = links.at(1);
            for release in [links.at(7), links.at(11), point(px(5.), px(200.))] {
                down(window, cx, first, MouseButton::Left);
                window.draw(cx).clear(cx);
                up(window, cx, release, MouseButton::Left);
                up(window, cx, first, MouseButton::Left);
                assert!(links.clicks.borrow().is_empty());
            }
            down(window, cx, first, MouseButton::Left);
            up(window, cx, first, MouseButton::Left);
            assert_eq!(*links.clicks.borrow(), [0]);
        });
    }

    #[crate::test]
    fn interactive_text_ignores_a_press_after_a_missed_release(cx: &mut TestAppContext) {
        with_links(cx, |links, window, cx| {
            let first = links.at(1);
            let outside = point(px(5.), px(200.));
            for repaint in [false, true] {
                down(window, cx, first, MouseButton::Left);
                if repaint {
                    window.dispatch_mouse_move(outside, cx);
                    window.draw(cx).clear(cx);
                }
                down(window, cx, outside, MouseButton::Left);
                up(window, cx, first, MouseButton::Left);
            }
            let second = links.at(11);
            down(window, cx, second, MouseButton::Left);
            up(window, cx, second, MouseButton::Left);
            assert_eq!(*links.clicks.borrow(), [1]);
        });
    }

    #[crate::test]
    fn interactive_text_shows_tooltips_again_after_a_missed_release(cx: &mut TestAppContext) {
        use crate::InteractiveElement as _;

        struct Tooltip;

        impl Render for Tooltip {
            fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
                div().size(px(20.)).debug_selector(|| "tooltip".into())
            }
        }

        struct Links(TextLayout);

        impl Render for Links {
            fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
                let text = StyledText::new("first and second");
                self.0 = text.layout().clone();
                InteractiveText::new("links", text)
                    .on_click(vec![0..5, 10..16], |_, _, _| {})
                    .tooltip(|_, _, cx| Some(cx.new(|_| Tooltip).into()))
            }
        }

        let (view, cx) = cx.add_window_view(|_, _| Links(TextLayout::default()));
        let link = view.read_with(cx, |view, _| {
            view.0.position_for_index(1).unwrap() + point(px(1.), px(1.))
        });
        let wait = |cx: &mut crate::VisualTestContext| {
            cx.executor()
                .advance_clock(std::time::Duration::from_millis(500));
            cx.run_until_parked();
        };
        cx.simulate_mouse_down(link, MouseButton::Left, Default::default());
        cx.simulate_mouse_move(link, MouseButton::Left, Default::default());
        wait(cx);
        assert!(cx.debug_bounds("tooltip").is_none());

        cx.simulate_mouse_move(point(px(5.), px(200.)), None, Default::default());
        cx.simulate_mouse_move(link, None, Default::default());
        wait(cx);
        assert!(cx.debug_bounds("tooltip").is_some());
    }

    #[crate::test]
    fn interactive_text_ignores_secondary_button(cx: &mut TestAppContext) {
        with_links(cx, |links, window, cx| {
            let first = links.at(1);
            down(window, cx, first, MouseButton::Right);
            window.draw(cx).clear(cx);
            up(window, cx, first, MouseButton::Right);
            up(window, cx, first, MouseButton::Left);
            assert!(links.clicks.borrow().is_empty());

            down(window, cx, first, MouseButton::Left);
            down(window, cx, links.at(11), MouseButton::Right);
            up(window, cx, first, MouseButton::Right);
            assert!(links.clicks.borrow().is_empty());
            up(window, cx, first, MouseButton::Left);
            assert_eq!(*links.clicks.borrow(), [0]);
        });
    }

    #[crate::test]
    fn text_measurement_depends_only_on_its_inputs(cx: &mut crate::TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window, cx| {
            let text = SharedString::from("Several words that wrap in a narrow parent");
            let narrow = Size {
                width: crate::AvailableSpace::Definite(crate::px(60.)),
                height: crate::AvailableSpace::MaxContent,
            };
            let wide = Size {
                width: crate::AvailableSpace::Definite(crate::px(2000.)),
                ..narrow
            };
            let unconstrained = Size {
                width: crate::AvailableSpace::MaxContent,
                ..narrow
            };
            // The height of the lines a layout would paint.
            let painted_height = |layout: &TextLayout| {
                layout.0.borrow().as_ref().map(|measured| {
                    measured
                        .lines
                        .iter()
                        .map(|line| line.size(measured.line_height).height)
                        .sum::<Pixels>()
                })
            };
            let fresh_size =
                |space: Size<crate::AvailableSpace>, window: &mut Window, cx: &mut App| {
                    TextLayout::default()
                        .measurement(text.clone(), None, window)
                        .measure(Size::default(), space, false, window, cx)
                };

            let layout = TextLayout::default();
            let mut measure = layout.measurement(text.clone(), None, window);
            let narrow_size = measure.measure(Size::default(), narrow, true, window, cx);
            // An unconstrained probe measures the unwrapped text, rather than answering
            // with the size of whatever was measured before it.
            let unconstrained_size =
                measure.measure(Size::default(), unconstrained, false, window, cx);
            assert_eq!(unconstrained_size, fresh_size(unconstrained, window, cx));
            assert!(unconstrained_size.size.width > narrow_size.size.width);
            assert!(unconstrained_size.size.height < narrow_size.size.height);

            // Probes don't replace the lines kept for painting; the final measurement does.
            assert_eq!(painted_height(&layout), Some(narrow_size.size.height));
            let wide_size = measure.measure(Size::default(), wide, false, window, cx);
            assert!(wide_size.size.height < narrow_size.size.height);
            assert_eq!(painted_height(&layout), Some(narrow_size.size.height));
            measure.measure(Size::default(), wide, true, window, cx);
            assert_eq!(painted_height(&layout), Some(wide_size.size.height));

            // A measure with the same inputs takes over the lines, and measures the same
            // as one measuring from scratch.
            let next_layout = TextLayout::default();
            let mut next = next_layout.measurement(text.clone(), None, window);
            assert!(next.reuse_measurement(&mut measure));
            assert_eq!(painted_height(&next_layout), Some(wide_size.size.height));
            for space in [narrow, wide, unconstrained] {
                assert_eq!(
                    next.measure(Size::default(), space, false, window, cx),
                    fresh_size(space, window, cx)
                );
            }

            let mut changed = TextLayout::default().measurement("Other text".into(), None, window);
            assert!(!changed.reuse_measurement(&mut next));
        });
    }

    #[test]
    fn test_into_element_for() {
        use crate::{ParentElement as _, SharedString, div};
        use std::borrow::Cow;

        let _ = div().child("static str");
        let _ = div().child("String".to_string());
        let _ = div().child(Cow::Borrowed("Cow"));
        let _ = div().child(SharedString::from("SharedString"));
    }

    #[test]
    fn text_macro_id() {
        // one call to `text!` = one id
        fn make_text_stable_id(happy: bool) -> Text {
            text!(if happy { "happy" } else { "sad" })
        }

        // two calls to `text!` = two ids
        fn make_text_unstable_id(happy: bool) -> Text {
            if happy { text!("happy") } else { text!("sad") }
        }

        assert_eq!(make_text_stable_id(false).id, make_text_stable_id(true).id);
        assert_ne!(
            make_text_unstable_id(false).id,
            make_text_unstable_id(true).id
        );
    }

    #[test]
    fn compute_runs_matches_text_style_highlight() {
        use crate::{FontStyle, FontWeight, StrikethroughStyle, UnderlineStyle};

        let default_style = TextStyle {
            color: crate::white(),
            font_weight: FontWeight::NORMAL,
            font_style: FontStyle::Normal,
            background_color: Some(crate::black()),
            ..TextStyle::default()
        };
        let text = "aa bb cc dd";
        let highlights = vec![
            (
                0..0,
                HighlightStyle {
                    color: Some(crate::red()),
                    ..Default::default()
                },
            ),
            (
                3..5,
                HighlightStyle {
                    color: Some(crate::red().opacity(0.5)),
                    font_weight: Some(FontWeight::BOLD),
                    font_style: Some(FontStyle::Italic),
                    background_color: Some(crate::blue()),
                    underline: Some(UnderlineStyle {
                        thickness: px(1.),
                        ..Default::default()
                    }),
                    strikethrough: Some(StrikethroughStyle {
                        thickness: px(1.),
                        ..Default::default()
                    }),
                    fade_out: Some(0.25),
                },
            ),
            (5..8, HighlightStyle::color(crate::green())),
        ];

        let actual = StyledText::compute_runs(text, &default_style, highlights.clone());
        let expected = vec![
            default_style.clone().highlight(highlights[0].1).to_run(0),
            default_style.to_run(3),
            default_style.clone().highlight(highlights[1].1).to_run(2),
            default_style.clone().highlight(highlights[2].1).to_run(3),
            default_style.to_run(3),
        ];
        assert_eq!(actual, expected);
        assert!(StyledText::compute_runs("", &default_style, []).is_empty());
        assert_eq!(
            StyledText::compute_runs("abc", &default_style, []),
            vec![default_style.to_run(3)]
        );
    }

    #[crate::test]
    fn highlighted_text_follows_highlights_and_inherited_style(cx: &mut TestAppContext) {
        #[derive(Default)]
        struct Highlighted {
            color: crate::Hsla,
            highlights: Vec<(Range<usize>, HighlightStyle)>,
            layout: TextLayout,
        }

        impl Render for Highlighted {
            fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
                let text = StyledText::new("let x = 1;").with_highlights(self.highlights.clone());
                self.layout = text.layout().clone();
                div().text_color(self.color).child(text)
            }
        }

        let (view, cx) = cx.add_window_view(|_, _| Highlighted::default());
        let keyword = vec![(0..3, HighlightStyle::color(crate::blue()))];
        let faded = vec![(
            0..3,
            HighlightStyle {
                fade_out: Some(0.5),
                ..Default::default()
            },
        )];
        let both = vec![keyword[0].clone(), (8..9, crate::green().into())];
        for (color, highlights) in [
            (crate::red(), keyword.clone()),
            (crate::red(), keyword.clone()),
            (crate::black(), keyword),
            (crate::black(), faded.clone()),
            (crate::red(), faded),
            (crate::red(), both),
            (crate::red(), Vec::new()),
        ] {
            view.update(cx, |view, cx| {
                view.color = color;
                view.highlights = highlights.clone();
                cx.notify();
            });
            cx.run_until_parked();

            let style = TextStyle {
                color,
                ..Default::default()
            };
            let expected = StyledText::compute_runs("let x = 1;", &style, highlights)
                .into_iter()
                .map(|run| (run.len, run.color))
                .collect::<Vec<_>>();
            let layout = view.read_with(cx, |view, _| view.layout.clone());
            let painted = layout.0.borrow().as_ref().unwrap().lines[0]
                .decoration_runs
                .iter()
                .map(|run| (run.len as usize, run.color))
                .collect::<Vec<_>>();
            assert_eq!(painted, expected);
        }
    }

    #[crate::test]
    fn deferred_default_run_reuses_and_invalidates_on_style_change(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window, cx| {
            let space = Size {
                width: crate::AvailableSpace::Definite(px(200.)),
                height: crate::AvailableSpace::MaxContent,
            };
            let text = SharedString::from("hello");
            let base_layout = TextLayout::default();
            let mut base = base_layout.measurement(text.clone(), None, window);
            assert!(base.runs.is_none());
            base.measure(Size::default(), space, true, window, cx);
            assert_eq!(
                base_layout.0.borrow().as_ref().unwrap().lines[0].decoration_runs[0].color,
                window.text_style().color
            );

            let reused_layout = TextLayout::default();
            let mut reused = reused_layout.measurement(text.clone(), None, window);
            assert!(reused.reuse_measurement(&mut base));

            let mut red_style = window.text_style();
            red_style.color = crate::red();
            let colored_layout = TextLayout::default();
            let mut colored =
                colored_layout.measurement_with_style(text.clone(), None, red_style, window);
            assert!(!colored.reuse_measurement(&mut reused));
            colored.measure(Size::default(), space, true, window, cx);
            assert_eq!(
                colored_layout.0.borrow().as_ref().unwrap().lines[0].decoration_runs[0].color,
                crate::red()
            );

            let explicit_layout = TextLayout::default();
            let mut explicit = explicit_layout.measurement(
                text,
                Some(vec![window.text_style().to_run(5)]),
                window,
            );
            assert!(!explicit.reuse_measurement(&mut reused));
        });

        let styled = StyledText::new("plain")
            .with_highlights([])
            .with_font_family_overrides([]);
        let layout = styled.layout().clone();
        cx.draw(point(px(0.), px(0.)), size(px(120.), px(40.)), |_, _| {
            styled
        });
        assert_eq!(layout.text(), "plain");
        assert_eq!(layout.len(), 5);
    }

    #[test]
    fn text_layout_inner_and_interactive_text_state_stay_compact() {
        assert!(
            size_of::<TextLayoutInner>() <= 224,
            "TextLayoutInner grew to {} bytes",
            size_of::<TextLayoutInner>()
        );
        assert!(
            size_of::<InteractiveTextState>() <= 16,
            "InteractiveTextState grew to {} bytes",
            size_of::<InteractiveTextState>()
        );
        let default_state = InteractiveTextState::default();
        assert!(default_state.pointer.is_none());
        assert!(default_state.tooltip.is_none());
    }

    #[gpui::test]
    fn interactive_text_without_tooltip_skips_tooltip_state_and_clears_on_removal(
        cx: &mut TestAppContext,
    ) {
        struct ProbeInteractiveText {
            inner: InteractiveText,
            observed: Rc<RefCell<Option<(bool, bool)>>>,
        }

        impl Element for ProbeInteractiveText {
            type RequestLayoutState = <InteractiveText as Element>::RequestLayoutState;
            type PrepaintState = <InteractiveText as Element>::PrepaintState;

            fn id(&self) -> Option<ElementId> {
                self.inner.id()
            }

            fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
                None
            }

            fn request_layout(
                &mut self,
                global_id: Option<&GlobalElementId>,
                inspector_id: Option<&InspectorElementId>,
                window: &mut Window,
                cx: &mut App,
            ) -> (LayoutId, Self::RequestLayoutState) {
                self.inner
                    .request_layout(global_id, inspector_id, window, cx)
            }

            fn prepaint(
                &mut self,
                global_id: Option<&GlobalElementId>,
                inspector_id: Option<&InspectorElementId>,
                bounds: Bounds<Pixels>,
                state: &mut Self::RequestLayoutState,
                window: &mut Window,
                cx: &mut App,
            ) -> Self::PrepaintState {
                self.inner
                    .prepaint(global_id, inspector_id, bounds, state, window, cx)
            }

            fn paint(
                &mut self,
                global_id: Option<&GlobalElementId>,
                inspector_id: Option<&InspectorElementId>,
                bounds: Bounds<Pixels>,
                request_layout: &mut Self::RequestLayoutState,
                prepaint: &mut Self::PrepaintState,
                window: &mut Window,
                cx: &mut App,
            ) {
                self.inner.paint(
                    global_id,
                    inspector_id,
                    bounds,
                    request_layout,
                    prepaint,
                    window,
                    cx,
                );
                if let Some(id) = global_id {
                    window.with_element_state_mut::<InteractiveTextState, _>(id, |state, _| {
                        let state = state.as_ref().expect("interactive text state must exist");
                        *self.observed.borrow_mut() =
                            Some((state.pointer.is_some(), state.tooltip.is_some()));
                    });
                }
            }
        }

        struct ToggleTooltipText {
            with_tooltip: bool,
            observed: Rc<RefCell<Option<(bool, bool)>>>,
        }

        impl Render for ToggleTooltipText {
            fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
                let mut text = InteractiveText::new("toggle-text", StyledText::new("hello"))
                    .on_click(vec![0..5], |_, _, _| {});
                if self.with_tooltip {
                    text = text.tooltip(|_, _, _| None);
                }
                ProbeInteractiveText {
                    inner: text,
                    observed: self.observed.clone(),
                }
            }
        }

        let observed = Rc::new(RefCell::new(None));
        let (view, cx) = cx.add_window_view(|_, _| ToggleTooltipText {
            with_tooltip: false,
            observed: observed.clone(),
        });
        cx.run_until_parked();
        assert_eq!(*observed.borrow(), Some((true, false)));

        view.update(cx, |this, cx| {
            this.with_tooltip = true;
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(*observed.borrow(), Some((true, true)));

        view.update(cx, |this, cx| {
            this.with_tooltip = false;
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(*observed.borrow(), Some((true, false)));
    }
}
