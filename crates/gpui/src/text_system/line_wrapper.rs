use crate::{
    FontId, FontRun, LineWrapperHandle, Pixels, SharedString, TextRun, TextSystem, WrappedLine, px,
};
use gpui_util::collections::FxHashMap;
use smallvec::SmallVec;
use std::{borrow::Cow, iter, ops::Range, sync::Arc};
use unicode_segmentation::UnicodeSegmentation;

/// Determines whether to truncate text from the start or end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TruncateFrom {
    /// Truncate text from the start.
    Start,
    /// Truncate text from the end.
    End,
    /// Truncate text from the middle, preserving the start and end.
    Middle,
}

/// Controls how soft-wrapped continuation lines are indented.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IndentAdjustment {
    /// No indent - continuation lines start at column 0.
    NoIndent,
    /// Match the original line's leading whitespace.
    #[default]
    SameIndent,
    /// Add N extra columns of indent (in space-character widths).
    ExtraColumns(u32),
}

/// The GPUI line wrapper, used to wrap lines of text to a given width.
pub struct LineWrapper {
    text_system: Arc<TextSystem>,
    pub(crate) font_id: FontId,
    pub(crate) font_size: Pixels,
    char_widths: Box<CharWidthCache>,
    text_buffer: String,
}

/// The displayed text, its styles and the removed byte ranges in reverse source order.
type TruncatedText<'a> = (
    SharedString,
    Cow<'a, [TextRun]>,
    SmallVec<[Range<usize>; 1]>,
);

const MAX_POOLED_NON_ASCII_WIDTHS: usize = 4096;

/// Cached character widths for one font and size.
pub(crate) struct CharWidthCache {
    ascii: [Option<Pixels>; 128],
    other: FxHashMap<char, Pixels>,
    /// Widths of graphemes with several characters, such as emoji sequences.
    graphemes: FxHashMap<Box<str>, Pixels>,
}

impl Default for CharWidthCache {
    fn default() -> Self {
        Self {
            ascii: [None; 128],
            other: FxHashMap::default(),
            graphemes: FxHashMap::default(),
        }
    }
}

/// Measures graphemes of styled text whose runs don't use the wrapper's own font.
#[derive(Default)]
struct RunFonts {
    /// One wrapper for each font other than the wrapper's own.
    wrappers: SmallVec<[LineWrapperHandle; 1]>,
    /// Конец каждого участка формирования глифов и индекс его обёртки.
    /// `None` означает основной шрифт.
    runs: SmallVec<[(usize, Option<usize>); 1]>,
}

impl RunFonts {
    fn grapheme_width(&mut self, ix: usize, grapheme: &str) -> Option<Pixels> {
        let run_ix = self.runs.partition_point(|&(end, _)| end <= ix);
        let wrapper_ix = self.runs.get(run_ix)?.1?;
        Some(self.wrappers[wrapper_ix].width_for_grapheme(grapheme))
    }

    /// The bytes of the run at `ix`, up to `len`.
    fn run_at(&self, ix: usize, len: usize) -> Range<usize> {
        let run_ix = self.runs.partition_point(|&(end, _)| end <= ix);
        let start = run_ix
            .checked_sub(1)
            .map_or(0, |previous| self.runs[previous].0);
        start..self.runs.get(run_ix).map_or(len, |&(end, _)| end.min(len))
    }
}

/// The side of a cut whose text is kept.
#[derive(Clone, Copy)]
enum Kept {
    Before,
    After,
}

/// Whether letters change their shape and width with the graphemes next to them. They join in
/// Arabic, Syriac and Mongolian, stack in Gurmukhi, Kannada, Sinhala, Burmese and Tai Tham, and
/// form ligatures in Tamil.
fn is_joining(c: char) -> bool {
    matches!(
        c,
        '\u{600}'..='\u{8ff}'
            | '\u{a00}'..='\u{a7f}'
            | '\u{b80}'..='\u{bff}'
            | '\u{c80}'..='\u{cff}'
            | '\u{d80}'..='\u{dff}'
            | '\u{1000}'..='\u{109f}'
            | '\u{1800}'..='\u{18af}'
            | '\u{1a20}'..='\u{1aaf}'
            | '\u{200c}'..='\u{200d}'
            | '\u{fb50}'..='\u{fdff}'
            | '\u{fe70}'..='\u{fefc}'
    )
}

/// The letters of `text` that are joined with `letter` on the `kept` side, with and without it.
/// Letters in another `run` have a font of their own and aren't joined.
fn joined_letters(text: &str, letter: Range<usize>, run: Range<usize>, kept: Kept) -> (&str, &str) {
    // Letters only depend on the ones close by. Don't shape a long word again for each of them.
    const MAX_CONTEXT: usize = 32;

    match kept {
        Kept::Before => {
            let close_by = text.floor_char_boundary(letter.start.saturating_sub(MAX_CONTEXT));
            let from = run.start.max(close_by).min(letter.start);
            let before = &text[from..letter.start];
            let word = from + before.trim_end_matches(is_joining).len();
            (&text[word..letter.end], &text[word..letter.start])
        }
        Kept::After => {
            let close_by = text.ceil_char_boundary(letter.end + MAX_CONTEXT);
            let to = run.end.min(close_by).max(letter.end);
            let after = &text[letter.end..to];
            let word = to - after.trim_start_matches(is_joining).len();
            (&text[letter.start..word], &text[letter.end..word])
        }
    }
}

/// Chooses row starts in display order. Callers supply grapheme or shaped
/// cluster positions in their own coordinate space.
pub(super) struct WrapState<B> {
    start: (B, Pixels),
    preferred: Option<(B, Pixels)>,
}

impl<B: Copy + Ord> WrapState<B> {
    pub(super) fn new(start: B) -> Self {
        Self::at((start, Pixels::ZERO))
    }

    pub(super) fn at(start: (B, Pixels)) -> Self {
        Self {
            start,
            preferred: None,
        }
    }

    pub(super) fn prefer(&mut self, boundary: (B, Pixels)) {
        self.preferred = Some(boundary);
    }

    pub(super) fn overflows(&self, end: Pixels, wrap_width: Pixels) -> bool {
        end - self.start.1 > wrap_width
    }

    /// Retry the same item after a break: a suffix moved to a preferred
    /// boundary can still need an emergency break before the current item.
    pub(super) fn next_break(
        &mut self,
        item: (B, Pixels),
        end: Pixels,
        wrap_width: Pixels,
    ) -> Option<(B, Pixels)> {
        let overflows = self.overflows(end, wrap_width);
        if item.0 <= self.start.0 || !overflows {
            // An oversized first item stays intact on its own row.
            return None;
        }
        self.start = self
            .preferred
            .take()
            .filter(|&(boundary, _)| boundary > self.start.0)
            .unwrap_or(item);
        Some(self.start)
    }
}

impl LineWrapper {
    /// The maximum indent that can be applied to a line.
    pub const MAX_INDENT: u32 = 256;

    pub(crate) fn new(
        font_id: FontId,
        font_size: Pixels,
        text_system: Arc<TextSystem>,
        char_widths: Box<CharWidthCache>,
    ) -> Self {
        Self {
            text_system,
            font_id,
            font_size,
            char_widths,
            text_buffer: String::new(),
        }
    }

    pub(super) fn into_poolable_widths(self) -> Option<Box<CharWidthCache>> {
        let CharWidthCache {
            ascii: _,
            other,
            graphemes,
        } = &*self.char_widths;
        (other.len() + graphemes.len() <= MAX_POOLED_NON_ASCII_WIDTHS).then_some(self.char_widths)
    }

    /// Wrap a line of text to the given width with this wrapper's font and font size.
    pub fn wrap_line<'a>(
        &'a mut self,
        fragments: &'a [LineFragment],
        wrap_width: Pixels,
        indent_adjustment: IndentAdjustment,
    ) -> impl Iterator<Item = Boundary> + 'a {
        self.wrap_line_with_widths(fragments, wrap_width, indent_adjustment, |_, _| None)
    }

    /// `run_width` can replace the width of the grapheme at a byte index.
    fn wrap_line_with_widths<'a>(
        &'a mut self,
        fragments: &'a [LineFragment],
        wrap_width: Pixels,
        indent_adjustment: IndentAdjustment,
        mut run_width: impl FnMut(usize, &str) -> Option<Pixels> + 'a,
    ) -> impl Iterator<Item = Boundary> + 'a {
        let mut width = px(0.);
        let mut first_non_whitespace_ix = None;
        let mut base_indent = None;
        let mut wrapping = WrapState::new(0);
        let mut index = 0;
        let Self {
            text_buffer: text,
            char_widths,
            text_system,
            font_id,
            font_size,
        } = self;
        text.clear();
        for fragment in fragments {
            match fragment {
                LineFragment::Text {
                    text: fragment_text,
                } => text.push_str(fragment_text),
                // This placeholder keeps inline elements attached to adjacent words
                LineFragment::Element { len_utf8, .. } => {
                    text.extend(iter::repeat_n('a', *len_utf8));
                }
            }
        }
        let text = text.as_str();
        let is_ascii = text.is_ascii();
        let bytes = text.as_bytes();
        let mut break_indices = Self::break_indices(text).peekable();
        let mut grapheme_indices = (!is_ascii).then(|| {
            text.grapheme_indices(true)
                .map(|(index, _)| index)
                .peekable()
        });
        let char_widths = char_widths.as_mut();
        let mut width_for_grapheme = move |grapheme: &str| {
            width_for_grapheme(char_widths, grapheme, text_system, *font_id, *font_size)
        };
        let mut grapheme_start = (0, Pixels::ZERO);
        // The end of the text included in `width`. A grapheme is measured at its first character.
        let mut measured_end = 0;
        let mut measured_item = false;
        let mut candidates = fragments
            .iter()
            .flat_map(move |fragment| fragment.wrap_boundary_candidates());
        iter::from_fn(move || {
            loop {
                if measured_item {
                    let previous_wrap_ix = wrapping.start.0;
                    if let Some((ix, x)) = wrapping.next_break(grapheme_start, width, wrap_width) {
                        // Keep base indentation from the first row with non-space content.
                        // Earlier all-space rows must not pick up extra indentation.
                        if base_indent.is_none() {
                            base_indent = first_non_whitespace_ix.map(|first: usize| {
                                Self::MAX_INDENT.min(first.saturating_sub(previous_wrap_ix) as u32)
                            });
                        }
                        let next_indent = match indent_adjustment {
                            IndentAdjustment::NoIndent => 0,
                            IndentAdjustment::SameIndent => base_indent
                                .filter(|&indent| {
                                    // Leave at least two columns for a full-width character.
                                    width_for_grapheme(" ") * (indent + 2) as f32 <= wrap_width
                                })
                                .unwrap_or(0),
                            IndentAdjustment::ExtraColumns(extra) => {
                                if let Some(base_indent) = base_indent {
                                    let candidate = base_indent.saturating_add(extra);
                                    let space_width = width_for_grapheme(" ");
                                    // Reserve room for the carried suffix, or at least
                                    // two columns for a full-width character.
                                    let headroom = (width - x).max(space_width * 2.0);
                                    if space_width * candidate as f32 + headroom > wrap_width {
                                        0
                                    } else {
                                        Self::MAX_INDENT.min(candidate)
                                    }
                                } else {
                                    0
                                }
                            }
                        };
                        let indent_width = width_for_grapheme(" ") * next_indent as f32;
                        // Keep measured positions local to a row: a long
                        // fractional-width line need not accumulate offsets.
                        width = (width - x) + indent_width;
                        grapheme_start.1 = (grapheme_start.1 - x) + indent_width;
                        wrapping.start.1 = Pixels::ZERO;
                        return Some(Boundary::new(ix, next_indent));
                    }
                }

                let candidate = candidates.next()?;
                let ix = index;
                index += candidate.len_utf8();
                let is_grapheme_boundary = if let Some(grapheme_indices) = &mut grapheme_indices {
                    while grapheme_indices
                        .next_if(|position| *position < ix)
                        .is_some()
                    {}
                    grapheme_indices.next_if_eq(&ix).is_some()
                } else {
                    ix == 0 || !(bytes[ix - 1] == b'\r' && bytes[ix] == b'\n')
                };
                if is_grapheme_boundary {
                    grapheme_start = (ix, width);
                }
                while break_indices.next_if(|position| *position < ix).is_some() {}
                if break_indices.next_if_eq(&ix).is_some()
                    && is_grapheme_boundary
                    && first_non_whitespace_ix.is_some()
                {
                    wrapping.prefer((ix, width));
                }
                let item_width = match candidate {
                    WrapBoundaryCandidate::Char { character: c } => {
                        if c == '\n' {
                            measured_item = false;
                            continue;
                        }

                        if c != ' ' && first_non_whitespace_ix.is_none() {
                            first_non_whitespace_ix = Some(ix);
                        }

                        if ix < measured_end {
                            Pixels::ZERO
                        } else {
                            measured_end = match &mut grapheme_indices {
                                Some(grapheme_indices) if is_grapheme_boundary => {
                                    grapheme_indices.peek().copied().unwrap_or(text.len())
                                }
                                Some(_) | None => index,
                            };
                            let grapheme = &text[ix..measured_end];
                            let mut measure = |letters: &str| {
                                run_width(ix, letters)
                                    .unwrap_or_else(|| width_for_grapheme(letters))
                            };
                            if !is_ascii && grapheme.starts_with(is_joining) {
                                let (with, without) = joined_letters(
                                    text,
                                    ix..measured_end,
                                    0..text.len(),
                                    Kept::Before,
                                );
                                measure(with) - measure(without)
                            } else {
                                measure(grapheme)
                            }
                        }
                    }
                    WrapBoundaryCandidate::Element {
                        width: element_width,
                        ..
                    } => {
                        if first_non_whitespace_ix.is_none() {
                            first_non_whitespace_ix = Some(ix);
                        }

                        element_width
                    }
                };

                width += item_width;
                measured_item = true;
            }
        })
    }

    /// Returns the byte range to replace with the truncation affix, or `None`
    /// if the line fits. Both endpoints are grapheme boundaries.
    pub fn truncation_range(
        &mut self,
        line: &str,
        truncate_width: Pixels,
        truncation_affix: &str,
        truncate_from: TruncateFrom,
    ) -> Option<Range<usize>> {
        self.truncation_range_in_fonts(
            line,
            0,
            truncate_width,
            truncation_affix,
            &mut RunFonts::default(),
            truncate_from,
        )
    }

    /// `line` starts at byte `line_start` of the text that `fonts` describes.
    fn truncation_range_in_fonts(
        &mut self,
        line: &str,
        line_start: usize,
        truncate_width: Pixels,
        truncation_affix: &str,
        fonts: &mut RunFonts,
        truncate_from: TruncateFrom,
    ) -> Option<Range<usize>> {
        let mut width = px(0.);
        let suffix_width =
            self.line_affix_width(truncation_affix, fonts, line_start..line_start + line.len());
        let mut truncate_ix = 0;

        match truncate_from {
            TruncateFrom::Start => {
                truncate_ix = line.len();
                for (ix, grapheme) in line.grapheme_indices(true).rev() {
                    if width + suffix_width < truncate_width {
                        truncate_ix = ix + grapheme.len();
                    }

                    width += self.added_width(line, line_start, ix, grapheme, Kept::After, fonts);

                    if width > truncate_width {
                        return Some(0..truncate_ix);
                    }
                }
            }
            TruncateFrom::End => {
                for (ix, grapheme) in line.grapheme_indices(true) {
                    if width + suffix_width < truncate_width {
                        truncate_ix = ix;
                    }

                    width += self.added_width(line, line_start, ix, grapheme, Kept::Before, fonts);

                    if width > truncate_width {
                        return Some(trim_truncation_end(&line[..truncate_ix]).len()..line.len());
                    }
                }
            }
            TruncateFrom::Middle => {
                let total_width: Pixels = line
                    .grapheme_indices(true)
                    .map(|(ix, grapheme)| {
                        self.added_width(line, line_start, ix, grapheme, Kept::Before, fonts)
                    })
                    .sum();
                if total_width <= truncate_width {
                    return None;
                }

                let content_budget = truncate_width - suffix_width;
                if content_budget <= px(0.) {
                    return Some(0..line.len());
                }

                let front_budget = content_budget * (2.0 / 3.0);
                let back_budget = content_budget - front_budget;

                let mut front_width = px(0.);
                let mut front_end_ix = 0usize;
                for (ix, grapheme) in line.grapheme_indices(true) {
                    let grapheme_width =
                        self.added_width(line, line_start, ix, grapheme, Kept::Before, fonts);
                    if front_width + grapheme_width > front_budget {
                        break;
                    }
                    front_width += grapheme_width;
                    front_end_ix = ix + grapheme.len();
                }

                let mut back_width = px(0.);
                let mut back_start_ix = line.len();
                for (ix, grapheme) in line.grapheme_indices(true).rev() {
                    let grapheme_width =
                        self.added_width(line, line_start, ix, grapheme, Kept::After, fonts);
                    if back_width + grapheme_width > back_budget {
                        break;
                    }
                    back_width += grapheme_width;
                    back_start_ix = ix;
                }

                if front_end_ix >= back_start_ix {
                    return Some(0..line.len());
                }

                return Some(front_end_ix..back_start_ix);
            }
        }

        None
    }

    /// Truncate a line of text to the given width with this wrapper's font and font size.
    pub fn truncate_line<'a>(
        &mut self,
        line: SharedString,
        truncate_width: Pixels,
        truncation_affix: &str,
        runs: &'a [TextRun],
        truncate_from: TruncateFrom,
    ) -> (SharedString, Cow<'a, [TextRun]>) {
        let (text, runs, _) = self.truncate_line_with_cuts(
            line,
            truncate_width,
            truncation_affix,
            runs,
            truncate_from,
        );
        (text, runs)
    }

    pub(crate) fn truncate_line_with_cuts<'a>(
        &mut self,
        line: SharedString,
        truncate_width: Pixels,
        truncation_affix: &str,
        runs: &'a [TextRun],
        truncate_from: TruncateFrom,
    ) -> TruncatedText<'a> {
        let mut fonts = self.run_fonts(runs);
        if let Some(removed) = self.truncation_range_in_fonts(
            &line,
            0,
            truncate_width,
            truncation_affix,
            &mut fonts,
            truncate_from,
        ) {
            let result = SharedString::from(format!(
                "{}{truncation_affix}{}",
                &line[..removed.start],
                &line[removed.end..],
            ));
            let runs = truncate_runs(runs, removed.clone(), truncation_affix, truncate_from);
            (result, Cow::Owned(runs), SmallVec::from_buf([removed]))
        } else {
            (line, Cow::Borrowed(runs), SmallVec::new())
        }
    }

    /// Обрезает каждую строку из `lines`, ширина которой превышает `truncate_width`.
    /// Последняя из них заканчивается в `text` на байте `line_end`.
    pub(crate) fn truncate_hard_lines<'a>(
        &mut self,
        text: &str,
        lines: &[WrappedLine],
        mut line_end: usize,
        truncate_width: Pixels,
        truncation_affix: &str,
        runs: &'a [TextRun],
        truncate_from: TruncateFrom,
    ) -> TruncatedText<'a> {
        let mut fonts = self.run_fonts(runs);
        let mut cuts = SmallVec::<[Range<usize>; 1]>::new();
        for line in lines.iter().rev() {
            let line_start = line_end - line.text.len();
            if line.width() > truncate_width
                && let Some(removed) = self.truncation_range_in_fonts(
                    &line.text,
                    line_start,
                    truncate_width,
                    truncation_affix,
                    &mut fonts,
                    truncate_from,
                )
            {
                cuts.push(line_start + removed.start..line_start + removed.end);
            }
            line_end = line_start.saturating_sub(1);
        }
        if cuts.is_empty() {
            return (SharedString::new(text), Cow::Borrowed(runs), cuts);
        }

        let mut result = String::with_capacity(text.len());
        let mut kept_start = 0;
        for removed in cuts.iter().rev() {
            result.push_str(&text[kept_start..removed.start]);
            result.push_str(truncation_affix);
            kept_start = removed.end;
        }
        result.push_str(&text[kept_start..]);
        let runs = truncate_runs_at(
            runs,
            cuts.iter().rev().cloned(),
            truncation_affix,
            truncate_from,
        );
        (result.into(), Cow::Owned(runs), cuts)
    }

    /// Truncate text to fit within a given number of wrapped lines.
    ///
    /// Unlike `truncate_line` which treats the text as a flat width budget
    /// (`width * max_lines`), this method accounts for word-boundary wrapping:
    /// it walks through graphemes, tracking wrap boundaries and the
    /// truncation point simultaneously. When text overflows on the last
    /// allowed line, it truncates there and appends the affix.
    ///
    /// End truncation counts hard breaks and wraps continuations without indentation.
    pub fn truncate_wrapped_line<'a>(
        &mut self,
        text: SharedString,
        wrap_width: Pixels,
        max_lines: usize,
        truncation_affix: &str,
        runs: &'a [TextRun],
        truncate_from: TruncateFrom,
    ) -> (SharedString, Cow<'a, [TextRun]>) {
        let (text, runs, _) = self.truncate_wrapped_line_with_cuts(
            text,
            wrap_width,
            max_lines,
            truncation_affix,
            runs,
            truncate_from,
        );
        (text, runs)
    }

    pub(crate) fn truncate_wrapped_line_with_cuts<'a>(
        &mut self,
        text: SharedString,
        wrap_width: Pixels,
        max_lines: usize,
        truncation_affix: &str,
        runs: &'a [TextRun],
        truncate_from: TruncateFrom,
    ) -> TruncatedText<'a> {
        if max_lines == 0 {
            return (SharedString::default(), Cow::Borrowed(&[]), SmallVec::new());
        }
        match truncate_from {
            TruncateFrom::Start => {
                return self.truncate_wrapped_line_start(
                    text,
                    wrap_width,
                    max_lines,
                    truncation_affix,
                    runs,
                );
            }
            TruncateFrom::End => {}
            TruncateFrom::Middle => {
                return self.truncate_line_with_cuts(
                    text,
                    wrap_width,
                    truncation_affix,
                    runs,
                    truncate_from,
                );
            }
        }

        let mut fonts = self.run_fonts(runs);
        let affix_width = self.affix_width(truncation_affix, &mut fonts, text.len());

        let mut width = px(0.);
        let mut line = 0usize;
        let mut hard_line_start = 0;
        let mut saw_content = false;
        let mut wrapping = WrapState::new(0);
        let mut truncate_ix = 0usize;

        let mut break_indices = Self::break_indices(&text).peekable();
        let mut needs_truncation = false;
        'graphemes: for (ix, grapheme) in text.grapheme_indices(true) {
            // Consume boundaries on newlines too, so skipping an empty line does not
            // leave the iterator stuck before subsequent text.
            while break_indices.next_if(|index| *index < ix).is_some() {}
            let is_break = break_indices.next_if_eq(&ix).is_some();
            if grapheme == "\n" || grapheme == "\r\n" {
                if line == max_lines - 1 {
                    if text[ix + grapheme.len()..].trim().is_empty() {
                        let runs = truncate_runs(runs, ix..text.len(), "", TruncateFrom::End);
                        return (
                            SharedString::new(&text[..ix]),
                            Cow::Owned(runs),
                            SmallVec::new(),
                        );
                    }
                    needs_truncation = true;
                    break;
                }

                // Newline before the last line: it consumes a line.
                line += 1;
                width = px(0.);
                saw_content = false;
                hard_line_start = ix + grapheme.len();
                wrapping = WrapState::new(hard_line_start);
                truncate_ix = hard_line_start;
                continue;
            }

            if is_break && saw_content {
                wrapping.prefer((ix, width));
            }

            saw_content |= !grapheme.starts_with(' ');

            let mut item_start = (ix, width);
            width += self.added_width(&text, 0, ix, grapheme, Kept::Before, &mut fonts);
            while let Some((start, x)) = wrapping.next_break(item_start, width, wrap_width) {
                if line == max_lines - 1 {
                    needs_truncation = true;
                    break 'graphemes;
                }
                line += 1;
                width -= x;
                item_start.1 -= x;
                wrapping.start.1 = Pixels::ZERO;
                if line == max_lines - 1 {
                    // A preferred break can carry already-measured graphemes onto
                    // the last row. Recover its fitting prefix before retrying.
                    truncate_ix = start;
                    let mut prefix_width = Pixels::ZERO;
                    for (offset, carried) in text[start..ix].grapheme_indices(true) {
                        prefix_width += self.added_width(
                            &text,
                            0,
                            start + offset,
                            carried,
                            Kept::Before,
                            &mut fonts,
                        );
                        if prefix_width + affix_width > wrap_width {
                            break;
                        }
                        truncate_ix = start + offset + carried.len();
                    }
                }
            }
            if line == max_lines - 1 {
                // Wrapping leaves an oversized grapheme intact, but the
                // final row still has to fit the truncation width.
                if width > wrap_width {
                    needs_truncation = true;
                    break;
                }
                if width + affix_width <= wrap_width {
                    truncate_ix = ix + grapheme.len();
                }
            }
        }

        drop(break_indices);
        if needs_truncation {
            // Collapse blank lines, but keep the hard break when the first
            // grapheme on the last line doesn't fit beside the affix.
            let start = if saw_content { hard_line_start } else { 0 };
            let cut = start + trim_truncation_end(&text[start..truncate_ix]).len();
            let result = SharedString::from(format!("{}{truncation_affix}", &text[..cut]));
            let removed = cut..text.len();
            let runs = truncate_runs(runs, removed.clone(), truncation_affix, TruncateFrom::End);
            (result, Cow::Owned(runs), SmallVec::from_buf([removed]))
        } else {
            (text, Cow::Borrowed(runs), SmallVec::new())
        }
    }

    /// The byte offsets in `text` at which a line break is allowed.
    pub(crate) fn break_indices(text: &str) -> impl Iterator<Item = usize> {
        icu_segmenter::LineSegmenter::new_for_non_complex_scripts(Default::default())
            .segment_str(text)
    }

    #[inline(always)]
    fn width_for_grapheme(&mut self, grapheme: &str) -> Pixels {
        width_for_grapheme(
            &mut self.char_widths,
            grapheme,
            &self.text_system,
            self.font_id,
            self.font_size,
        )
    }

    fn width_for_text(&mut self, text: &str) -> Pixels {
        text.graphemes(true)
            .map(|grapheme| self.width_for_grapheme(grapheme))
            .sum()
    }

    fn grapheme_width_at(&mut self, ix: usize, grapheme: &str, fonts: &mut RunFonts) -> Pixels {
        fonts
            .grapheme_width(ix, grapheme)
            .unwrap_or_else(|| self.width_for_grapheme(grapheme))
    }

    /// The width that the grapheme at `ix` adds to the `kept` text next to it, where `line` starts
    /// at byte `line_start` of the text that `fonts` describes.
    ///
    /// Joined letters are measured as part of their word, which ends at the cut.
    fn added_width(
        &mut self,
        line: &str,
        line_start: usize,
        ix: usize,
        grapheme: &str,
        kept: Kept,
        fonts: &mut RunFonts,
    ) -> Pixels {
        let start = line_start + ix;
        if !grapheme.starts_with(is_joining) {
            return self.grapheme_width_at(start, grapheme, fonts);
        }
        let run = fonts.run_at(start, line_start + line.len());
        let run = run.start.saturating_sub(line_start)..run.end - line_start;
        let (with, without) = joined_letters(line, ix..ix + grapheme.len(), run, kept);
        self.grapheme_width_at(start, with, fonts) - self.grapheme_width_at(start, without, fonts)
    }

    fn run_fonts(&self, runs: &[TextRun]) -> RunFonts {
        let mut fonts = RunFonts::default();
        let mut end = 0;
        let mut previous = None;
        for run in runs.iter().filter(|run| run.len > 0) {
            end += run.len;
            let font_id = self.text_system.resolve_font(&run.font);
            if let Some((previous_run, previous_font_id)) = previous
                && font_id == previous_font_id
                && run.same_shaping_style(previous_run)
                && let Some((previous_end, _)) = fonts.runs.last_mut()
            {
                *previous_end = end;
                continue;
            }
            previous = Some((run, font_id));
            let wrapper_ix = (font_id != self.font_id).then(|| {
                let known = fonts
                    .wrappers
                    .iter()
                    .position(|wrapper| wrapper.font_id == font_id);
                known.unwrap_or_else(|| {
                    fonts.wrappers.push(
                        self.text_system
                            .line_wrapper(run.font.clone(), self.font_size),
                    );
                    fonts.wrappers.len() - 1
                })
            });
            fonts.runs.push((end, wrapper_ix));
        }
        fonts
    }

    fn line_affix_width(
        &mut self,
        affix: &str,
        fonts: &mut RunFonts,
        line: Range<usize>,
    ) -> Pixels {
        if line.start == 0 && fonts.runs.last().is_none_or(|&(end, _)| end <= line.end) {
            return self.affix_width(affix, fonts, line.end);
        }
        let first = fonts.runs.partition_point(|&(end, _)| end <= line.start);
        let mut width = Pixels::ZERO;
        for &(end, wrapper) in &fonts.runs[first..] {
            width = width.max(match wrapper {
                Some(ix) => fonts.wrappers[ix].width_for_text(affix),
                None => self.width_for_text(affix),
            });
            if end >= line.end {
                return width;
            }
        }
        width.max(self.width_for_text(affix))
    }

    /// The affix takes the font of the run at the cut, so make room for the widest one.
    fn affix_width(&mut self, affix: &str, fonts: &mut RunFonts, len: usize) -> Pixels {
        let mut width = Pixels::ZERO;
        if fonts.runs.last().is_none_or(|&(end, _)| end < len)
            || fonts.runs.iter().any(|(_, wrapper)| wrapper.is_none())
        {
            width = self.width_for_text(affix);
        }
        for wrapper in &mut fonts.wrappers {
            width = width.max(wrapper.width_for_text(affix));
        }
        width
    }

    /// Keeps the longest end of `text` that wraps into `max_lines` rows after the affix.
    fn truncate_wrapped_line_start<'a>(
        &mut self,
        text: SharedString,
        wrap_width: Pixels,
        max_lines: usize,
        truncation_affix: &str,
        runs: &'a [TextRun],
    ) -> TruncatedText<'a> {
        // Hard breaks consume rows but no horizontal space. Keep exact fits
        // as candidates until word wrapping decides how much fits.
        let hard_cut = text
            .rmatch_indices('\n')
            .nth(max_lines - 1)
            .map_or(0, |(ix, _)| ix + 1);
        let budget = wrap_width * max_lines;
        let mut fonts = self.run_fonts(runs);
        let affix_width = self.affix_width(truncation_affix, &mut fonts, text.len());
        let mut width = Pixels::ZERO;
        let mut min_cut = text.len();
        let mut can_keep_all = true;
        for (ix, grapheme) in text[hard_cut..].grapheme_indices(true).rev() {
            if !matches!(grapheme, "\n" | "\r\n") {
                let grapheme_width =
                    self.added_width(&text, 0, hard_cut + ix, grapheme, Kept::After, &mut fonts);
                if grapheme_width > wrap_width {
                    can_keep_all = false;
                    break;
                }
                width += grapheme_width;
            }
            // Summing fractional advances across rows can overshoot by a
            // fraction of a pixel. Only the final wrap decides exact fits.
            if width.floor() > budget {
                can_keep_all = false;
                break;
            }
            if (width + affix_width).floor() <= budget {
                min_cut = hard_cut + ix;
            }
        }
        if can_keep_all
            && (hard_cut == 0 || text[..hard_cut].trim().is_empty())
            && self.wraps_within(&text, hard_cut, "", wrap_width, max_lines, &mut fonts)
        {
            if hard_cut == 0 {
                return (text, Cow::Borrowed(runs), SmallVec::new());
            }
            let removed = 0..hard_cut;
            let runs = truncate_runs(runs, removed.clone(), "", TruncateFrom::Start);
            return (
                SharedString::new(&text[hard_cut..]),
                Cow::Owned(runs),
                SmallVec::from_buf([removed]),
            );
        }

        let cut = text[min_cut..]
            .grapheme_indices(true)
            .map(|(ix, _)| min_cut + ix)
            .find(|&end| {
                end > 0
                    && self.wraps_within(
                        &text,
                        end,
                        truncation_affix,
                        wrap_width,
                        max_lines,
                        &mut fonts,
                    )
            })
            .unwrap_or(text.len());
        let result = SharedString::from(format!("{truncation_affix}{}", &text[cut..]));
        let removed = 0..cut;
        let runs = truncate_runs(runs, removed.clone(), truncation_affix, TruncateFrom::Start);
        (result, Cow::Owned(runs), SmallVec::from_buf([removed]))
    }

    /// Whether `text`, with everything before `cut` replaced by `affix`, wraps into `max_lines`.
    fn wraps_within(
        &mut self,
        text: &str,
        cut: usize,
        affix: &str,
        wrap_width: Pixels,
        max_lines: usize,
        fonts: &mut RunFonts,
    ) -> bool {
        let text = format!("{affix}{}", &text[cut..]);
        let mut rows = 0;
        let mut next_line_start = 0;
        // Splitting inclusively omits the empty row after a final break.
        let mut lines = text
            .split_inclusive('\n')
            .chain(text.ends_with('\n').then_some(""));
        lines.all(|line| {
            let line_start = next_line_start;
            next_line_start += line.len();
            let line = line
                .strip_suffix("\r\n")
                .or_else(|| line.strip_suffix('\n'))
                .unwrap_or(line);
            let soft_breaks = self
                .wrap_line_with_widths(
                    &[LineFragment::text(line)],
                    wrap_width,
                    IndentAdjustment::NoIndent,
                    |ix, grapheme| {
                        // The affix takes the style of the last character it replaces.
                        let source_ix = match (line_start + ix).checked_sub(affix.len()) {
                            Some(kept_ix) => cut + kept_ix,
                            None => cut.saturating_sub(1),
                        };
                        fonts.grapheme_width(source_ix, grapheme)
                    },
                )
                .take(max_lines)
                .count();
            rows += 1 + soft_breaks;
            rows <= max_lines
        })
    }

    /// Replace the hidden suffix at a hard break with an affix. Only the last
    /// visible row may need to be shortened to make room for the affix.
    /// Ширина передаётся, если шейпинг показал, что целая строка не помещается.
    pub(crate) fn truncate_at_hard_break(
        &mut self,
        text: &str,
        hard_break: usize,
        width: Option<Pixels>,
        affix: &str,
        runs: &[TextRun],
    ) -> (SharedString, Vec<TextRun>) {
        let visible = &text[..hard_break];
        let visible = visible.strip_suffix('\r').unwrap_or(visible);
        let mut cut = visible.len();
        if let Some(width) = width {
            let row_start = visible.rfind('\n').map_or(0, |ix| ix + 1);
            let row = row_start..visible.len();
            let mut fonts = self.run_fonts(runs);
            let mut row_width = self.line_affix_width(affix, &mut fonts, row.clone());
            let mut graphemes = visible[row].grapheme_indices(true);
            // В конце полной строки суффикс может унаследовать шрифт перевода строки.
            // При более раннем срезе суффикс наследует шрифт видимой строки.
            if let Some((last_ix, _)) = graphemes.next_back() {
                cut = row_start + last_ix;
            }
            for (ix, grapheme) in graphemes {
                row_width +=
                    self.added_width(text, 0, row_start + ix, grapheme, Kept::Before, &mut fonts);
                if row_width > width {
                    cut = row_start + ix;
                    break;
                }
            }
        }
        // As where wrapped text is cut, no space or punctuation stays before the affix.
        if !affix.is_empty() {
            let row_start = visible[..cut].rfind('\n').map_or(0, |ix| ix + 1);
            cut = row_start + trim_truncation_end(&visible[row_start..cut]).len();
        }

        let truncated = SharedString::from(format!("{}{affix}", &text[..cut]));
        let runs = truncate_runs(runs, cut..text.len(), affix, TruncateFrom::End);
        (truncated, runs)
    }
}

fn trim_truncation_end(text: &str) -> &str {
    let end = text
        .grapheme_indices(true)
        .rev()
        .find(|(_, grapheme)| {
            !grapheme
                .chars()
                .all(|character| character.is_whitespace() || character.is_ascii_punctuation())
        })
        .map_or(0, |(index, grapheme)| index + grapheme.len());
    &text[..end]
}

/// Characters can combine into a narrower grapheme, such as the people of a family emoji, so a
/// grapheme with several characters is shaped as a whole.
#[inline(always)]
fn width_for_grapheme(
    char_widths: &mut CharWidthCache,
    grapheme: &str,
    text_system: &TextSystem,
    font_id: FontId,
    font_size: Pixels,
) -> Pixels {
    let mut chars = grapheme.chars();
    let Some(first) = chars.next() else {
        return Pixels::ZERO;
    };
    if chars.next().is_none() {
        return width_for_char(char_widths, first, text_system, font_id, font_size);
    }
    // The only ASCII grapheme with several characters is a line break.
    if first == '\r' {
        return grapheme
            .chars()
            .map(|c| width_for_char(char_widths, c, text_system, font_id, font_size))
            .sum();
    }
    if let Some(cached_width) = char_widths.graphemes.get(grapheme) {
        return *cached_width;
    }
    let run = FontRun {
        len: grapheme.len(),
        font_id,
    };
    let width = text_system.single_char_width(grapheme, font_size, &[run]);
    char_widths.graphemes.insert(grapheme.into(), width);
    width
}

#[inline(always)]
fn width_for_char(
    char_widths: &mut CharWidthCache,
    c: char,
    text_system: &TextSystem,
    font_id: FontId,
    font_size: Pixels,
) -> Pixels {
    if (c as u32) < 128 {
        if let Some(cached_width) = char_widths.ascii[c as usize] {
            cached_width
        } else {
            let width = text_system.layout_width(font_id, font_size, c);
            char_widths.ascii[c as usize] = Some(width);
            width
        }
    } else if let Some(cached_width) = char_widths.other.get(&c) {
        *cached_width
    } else {
        let width = text_system.layout_width(font_id, font_size, c);
        char_widths.other.insert(c, width);
        width
    }
}

pub(crate) fn truncate_runs(
    runs: &[TextRun],
    removed: Range<usize>,
    affix: &str,
    truncate_from: TruncateFrom,
) -> Vec<TextRun> {
    truncate_runs_at(runs, iter::once(removed), affix, truncate_from)
}

/// Replaces each of the `cuts`, which are in text order, with `affix`.
fn truncate_runs_at(
    runs: &[TextRun],
    cuts: impl Iterator<Item = Range<usize>>,
    affix: &str,
    truncate_from: TruncateFrom,
) -> Vec<TextRun> {
    let mut cuts = cuts.peekable();
    let mut result_runs = Vec::new();
    let mut push = |run: &TextRun, len: usize| {
        if len > 0 {
            result_runs.push(TextRun { len, ..run.clone() });
        }
    };
    let mut run_start = 0;
    for run in runs {
        let run_end = run_start + run.len;
        let mut kept_start = run_start;
        let mut len = 0;
        while let Some(removed) = cuts.peek()
            && removed.start < run_end
        {
            // Preserve the style on the removed side of the cut, including when the
            // cut falls exactly between differently styled runs.
            let (before, after) = match truncate_from {
                TruncateFrom::Start if removed.end <= run_end => (0, affix.len()),
                TruncateFrom::End | TruncateFrom::Middle if removed.start >= run_start => {
                    (affix.len(), 0)
                }
                TruncateFrom::Start | TruncateFrom::End | TruncateFrom::Middle => (0, 0),
            };
            push(run, len + removed.start.saturating_sub(kept_start) + before);
            len = after;
            kept_start = removed.end.min(run_end);
            if removed.end > run_end {
                break;
            }
            cuts.next();
        }
        push(run, len + run_end - kept_start);
        run_start = run_end;
    }

    result_runs
}

/// A fragment of a line that can be wrapped.
pub enum LineFragment<'a> {
    /// A text fragment consisting of characters.
    Text {
        /// The text content of the fragment.
        text: &'a str,
    },
    /// A non-text element with a fixed width.
    Element {
        /// The width of the element in pixels.
        width: Pixels,
        /// The UTF-8 encoded length of the element.
        len_utf8: usize,
    },
}

impl<'a> LineFragment<'a> {
    /// Creates a new text fragment from the given text.
    pub fn text(text: &'a str) -> Self {
        LineFragment::Text { text }
    }

    /// Creates a new non-text element with the given width and UTF-8 encoded length.
    pub fn element(width: Pixels, len_utf8: usize) -> Self {
        LineFragment::Element { width, len_utf8 }
    }

    fn wrap_boundary_candidates(&self) -> impl Iterator<Item = WrapBoundaryCandidate> {
        let text = match self {
            LineFragment::Text { text } => text,
            LineFragment::Element { .. } => "\0",
        };
        text.chars().map(move |character| {
            if let LineFragment::Element { width, len_utf8 } = self {
                WrapBoundaryCandidate::Element {
                    width: *width,
                    len_utf8: *len_utf8,
                }
            } else {
                WrapBoundaryCandidate::Char { character }
            }
        })
    }
}

enum WrapBoundaryCandidate {
    Char { character: char },
    Element { width: Pixels, len_utf8: usize },
}

impl WrapBoundaryCandidate {
    fn len_utf8(&self) -> usize {
        match self {
            WrapBoundaryCandidate::Char { character } => character.len_utf8(),
            WrapBoundaryCandidate::Element { len_utf8: len, .. } => *len,
        }
    }
}

/// A boundary between two lines of text.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Boundary {
    /// The index of the last character in a line
    pub ix: usize,
    /// The indent of the next line.
    pub next_indent: u32,
}

impl Boundary {
    fn new(ix: usize, next_indent: u32) -> Self {
        Self { ix, next_indent }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Bounds, DevicePixels, Font, FontFeatures, FontMetrics, FontStyle, FontWeight, GlyphId,
        LineLayout, NoopTextSystem, PlatformTextSystem, RenderGlyphParams, Result, Size,
        TestAppContext, TestDispatcher, TextRenderingMode, WindowTextSystem, font,
    };
    #[cfg(target_os = "macos")]
    use crate::{TextRun, WrapBoundary};
    use itertools::Itertools as _;
    use proptest::prelude::*;

    #[test]
    fn font_installation_evicts_idle_widths_and_rejects_late_returns() {
        let system = Arc::new(TextSystem::new(Arc::new(NoopTextSystem::new())));
        let checkout = || system.line_wrapper(font("Lilex"), px(10.));
        let mut active = checkout();
        let mut idle = checkout();
        for wrapper in [&mut active, &mut idle] {
            wrapper.char_widths.other.insert('界', px(99.));
        }
        drop(idle);
        assert_eq!(checkout().width_for_grapheme("界"), px(99.));
        system.add_fonts(Vec::new()).unwrap();
        assert!(system.wrapper_pool.lock().is_empty());
        let mut fresh = checkout();
        assert_eq!(fresh.width_for_grapheme("界"), px(6.));
        drop(active);
        assert!(system.wrapper_pool.lock().is_empty());
    }

    #[test]
    fn oversized_width_cache_is_discarded_only_on_return() {
        let system = Arc::new(TextSystem::new(Arc::new(NoopTextSystem::new())));
        let mut wrapper = system.line_wrapper(font("Lilex"), px(10.));
        for c in ('\u{4e00}'..='\u{9fff}').take(MAX_POOLED_NON_ASCII_WIDTHS + 1) {
            wrapper.width_for_grapheme(c.encode_utf8(&mut [0; 4]));
        }
        assert_eq!(
            wrapper.char_widths.other.len(),
            MAX_POOLED_NON_ASCII_WIDTHS + 1
        );
        drop(wrapper);
        assert!(system.wrapper_pool.lock().is_empty());
    }

    fn build_wrapper() -> LineWrapper {
        let dispatcher = TestDispatcher::new(0);
        let cx = TestAppContext::build(dispatcher, None);
        let id = cx.text_system().resolve_font(&font("Lilex"));
        LineWrapper::new(id, px(16.), cx.text_system().clone(), Box::default())
    }

    /// The no-op shaper advances six pixels per UTF-16 code unit at this size.
    fn fixed_width_system() -> (LineWrapper, WindowTextSystem) {
        let system = Arc::new(TextSystem::new(Arc::new(NoopTextSystem::new())));
        let wrapper = LineWrapper::new(
            system.resolve_font(&font("Lilex")),
            px(10.),
            system.clone(),
            Box::default(),
        );
        (wrapper, WindowTextSystem::new(system))
    }

    /// A letter takes ten pixels, or none if it is combined with the letter before it.
    struct StackingTextSystem;

    impl PlatformTextSystem for StackingTextSystem {
        fn add_fonts(&self, _: Vec<Cow<'static, [u8]>>) -> Result<()> {
            Ok(())
        }
        fn all_font_names(&self) -> Vec<String> {
            Vec::new()
        }
        fn font_id(&self, font: &Font) -> Result<FontId> {
            NoopTextSystem::new().font_id(font)
        }
        fn font_metrics(&self, font_id: FontId) -> FontMetrics {
            NoopTextSystem::new().font_metrics(font_id)
        }
        fn typographic_bounds(&self, font_id: FontId, glyph_id: GlyphId) -> Result<Bounds<f32>> {
            NoopTextSystem::new().typographic_bounds(font_id, glyph_id)
        }
        fn advance(&self, font_id: FontId, glyph_id: GlyphId) -> Result<Size<f32>> {
            NoopTextSystem::new().advance(font_id, glyph_id)
        }
        fn glyph_for_char(&self, font_id: FontId, ch: char) -> Option<GlyphId> {
            NoopTextSystem::new().glyph_for_char(font_id, ch)
        }
        fn glyph_raster_bounds(&self, params: &RenderGlyphParams) -> Result<Bounds<DevicePixels>> {
            NoopTextSystem::new().glyph_raster_bounds(params)
        }
        fn rasterize_glyph(
            &self,
            params: &RenderGlyphParams,
            raster_bounds: Bounds<DevicePixels>,
        ) -> Result<(Size<DevicePixels>, Vec<u8>)> {
            NoopTextSystem::new().rasterize_glyph(params, raster_bounds)
        }
        fn recommended_rendering_mode(&self, _: FontId, _: Pixels) -> TextRenderingMode {
            TextRenderingMode::Grayscale
        }
        fn layout_line(&self, text: &str, font_size: Pixels, _: &[FontRun]) -> LineLayout {
            // The signs that combine the next letter with the one before them in Gurmukhi, Tamil,
            // Kannada, Sinhala and Burmese.
            let is_stacker = |c| {
                matches!(
                    c,
                    '\u{a4d}' | '\u{bcd}' | '\u{ccd}' | '\u{dca}' | '\u{200d}' | '\u{1039}'
                )
            };
            let mut previous = ' ';
            let mut letters = 0;
            for c in text.chars() {
                letters += usize::from(!is_stacker(c) && !is_stacker(previous));
                previous = c;
            }
            LineLayout {
                font_size,
                width: px(10.) * letters,
                len: text.len(),
                ..Default::default()
            }
        }
    }

    #[test]
    fn truncation_measures_stacked_letters_in_their_word() {
        let system = Arc::new(TextSystem::new(Arc::new(StackingTextSystem)));
        let mut wrapper = system.line_wrapper(font("Lilex"), px(10.));
        for (text, kept) in [
            // Each word is three letters wide.
            ("ਪੜ੍ਹਨ ਪੜ੍ਹਨ ਪੜ੍ਹਨ", "ਪੜ੍ਹਨ ਪੜ੍ਹਨ…"),
            ("பக்ஷி பக்ஷி பக்ஷி", "பக்ஷி பக்ஷி…"),
            ("ಕನ್ನಡ ಕನ್ನಡ ಕನ್ನಡ", "ಕನ್ನಡ ಕನ್ನಡ…"),
            (
                "මල්\u{200d}ලම මල්\u{200d}ලම මල්\u{200d}ලම",
                "මල්\u{200d}ලම මල්\u{200d}ලම…",
            ),
            ("ကမ္မက ကမ္မက ကမ္မက", "ကမ္မက ကမ္မက…"),
        ] {
            let runs = [TextRun {
                len: text.len(),
                ..Default::default()
            }];
            let end = wrapper.truncate_line(text.into(), px(85.), "…", &runs, TruncateFrom::End);
            assert_eq!(end.0, kept);
            let all = wrapper.truncate_line(text.into(), px(110.), "…", &runs, TruncateFrom::End);
            assert_eq!(all.0, text);
        }
    }

    fn styled_bytes(runs: &[TextRun]) -> Vec<crate::Hsla> {
        runs.iter()
            .flat_map(|run| iter::repeat_n(run.color, run.len))
            .collect()
    }

    fn short_paragraphs(max_len: usize) -> impl Iterator<Item = String> {
        (0..=max_len).flat_map(|len| {
            iter::repeat_n(['a', ' ', '\n'], len)
                .multi_cartesian_product()
                .map(|chars| chars.into_iter().collect())
        })
    }

    fn expected_removal(
        text: &str,
        boundaries: &[usize],
        columns: usize,
        affix: &str,
        direction: TruncateFrom,
    ) -> Option<Range<usize>> {
        if text.encode_utf16().count() <= columns {
            return None;
        }
        let budget = columns.saturating_sub(affix.encode_utf16().count());
        let (front, back) = match direction {
            TruncateFrom::Start => (0, budget.saturating_sub(1)),
            TruncateFrom::End => (budget.saturating_sub(1), 0),
            TruncateFrom::Middle => (2 * budget / 3, budget / 3),
        };
        let mut start = *boundaries
            .iter()
            .rev()
            .find(|&&i| text[..i].encode_utf16().count() <= front)
            .unwrap();
        let end = *boundaries
            .iter()
            .find(|&&i| text[i..].encode_utf16().count() <= back)
            .unwrap();
        if direction == TruncateFrom::End {
            start = text[..start].trim_end_matches([' ', '!']).len();
        }
        Some(start..end)
    }

    proptest! {
        #[test]
        fn truncation_matches_styled_graphemes(
            parts in prop::collection::vec(
                (prop::sample::select(vec!["a", "é", "e\u{301}", "🦀", "👩‍💻", " ", "!"]), any::<bool>()),
                1..18,
            ),
            columns in 0usize..24,
            affix in prop::sample::select(vec!["", "…", "..", "🦀"]),
        ) {
            let (mut wrapper, _) = fixed_width_system();
            let mut text = String::new();
            let mut runs: Vec<TextRun> = Vec::new();
            let mut boundaries = vec![0];
            for (part, new_run) in parts {
                if runs.is_empty() || new_run {
                    let color = if runs.len().is_multiple_of(2) { crate::Hsla::red() } else { crate::Hsla::blue() };
                    runs.push(TextRun { color, ..Default::default() });
                }
                runs.last_mut().unwrap().len += part.len();
                text.push_str(part);
                boundaries.push(text.len());
            }
            let styles = styled_bytes(&runs);
            let split_runs = text.char_indices().map(|(i, ch)| TextRun {
                len: ch.len_utf8(),
                color: styles[i],
                ..Default::default()
            }).collect_vec();
            for direction in [TruncateFrom::Start, TruncateFrom::End, TruncateFrom::Middle] {
                let mut expected = text.clone();
                let mut expected_styles = styles.clone();
                if let Some(Range { start, end }) = expected_removal(&text, &boundaries, columns, affix, direction) {
                    let color = if direction == TruncateFrom::Start { styles[end - 1] } else { styles[start] };
                    expected.replace_range(start..end, affix);
                    expected_styles.splice(start..end, iter::repeat_n(color, affix.len()));
                }
                for input in [&runs, &split_runs] {
                    let (actual, actual_runs) = wrapper.truncate_line(
                        text.clone().into(), px(6.) * columns, affix, input, direction,
                    );
                    prop_assert_eq!(actual.as_ref(), &expected, "{:?} {:?}", text, direction);
                    prop_assert_eq!(&styled_bytes(&actual_runs), &expected_styles);
                    let mut offset = 0;
                    for run in actual_runs.iter() {
                        offset += run.len;
                        prop_assert!(actual.is_char_boundary(offset));
                    }
                }
            }
        }

        #[test]
        fn wrapping_agrees_with_shaping(
            parts in prop::collection::vec(prop::sample::select(vec!["a", "é", " ", "中", "🦀", "-"]), 1..32),
            columns in 1usize..12,
        ) {
            let (mut wrapper, system) = fixed_width_system();
            let text = parts.concat();
            let runs = generate_test_runs(&[text.len()]);
            let width = px(6.) * columns;
            let shaped = system.shape_text(text.clone().into(), px(10.), &runs, Some(width), None).unwrap();
            let expected = shaped[0].source_breaks().collect::<Vec<_>>();
            let fragments = parts.iter().map(|s| LineFragment::text(s)).collect::<Vec<_>>();
            for fragments in [&fragments[..], &[LineFragment::text(&text)]] {
                let actual = wrapper.wrap_line(fragments, width, IndentAdjustment::NoIndent)
                    .map(|boundary| boundary.ix).collect::<Vec<_>>();
                prop_assert_eq!(&actual, &expected, "{:?}", text);
            }
        }
    }

    #[test]
    fn truncation_reserves_the_wrapper_affix_for_unstyled_text() {
        let (mut wrapper, system) = fixed_width_system();
        let mut fonts = RunFonts::default();
        let end = TruncateFrom::End;
        assert_eq!(
            wrapper.truncation_range_in_fonts("defghij", 4, px(24.), "...", &mut fonts, end),
            Some(0..7)
        );

        let text = "abc\ndefghij";
        let lines = system
            .shape_text(
                text.into(),
                px(10.),
                &generate_test_runs(&[text.len()]),
                None,
                None,
            )
            .unwrap();
        for runs in [vec![], generate_test_runs(&[3])] {
            let (result, _, _) =
                wrapper.truncate_hard_lines(text, &lines, text.len(), px(24.), "...", &runs, end);
            assert_eq!(result, "abc\n...");
        }

        fonts
            .wrappers
            .push(wrapper.text_system.line_wrapper(font("Lilex"), px(5.)));
        fonts.runs.push((6, Some(0)));
        for start in [0, 4] {
            assert_eq!(
                wrapper.line_affix_width("...", &mut fonts, start..7),
                px(18.)
            );
            assert_eq!(
                wrapper.line_affix_width("...", &mut fonts, start..6),
                px(9.)
            );
        }
    }

    #[test]
    fn clamping_counts_hard_and_soft_rows() {
        let (_, system) = fixed_width_system();
        for text in short_paragraphs(4) {
            let runs = generate_test_runs(&[text.len()]);
            for width in [None, Some(px(6.)), Some(px(12.)), Some(px(18.))] {
                let all = system
                    .shape_text(text.clone().into(), px(10.), &runs, width, None)
                    .unwrap();
                for limit in 0..=3 {
                    let lines = system
                        .shape_text(text.clone().into(), px(10.), &runs, width, Some(limit))
                        .unwrap();
                    let expected = all
                        .iter()
                        .map(|line| line.row_count())
                        .sum::<usize>()
                        .min(limit);
                    assert_eq!(
                        lines.iter().map(|line| line.row_count()).sum::<usize>(),
                        expected,
                        "{text:?}, {width:?}, {limit} rows"
                    );
                }
            }
        }
    }

    #[test]
    fn wrapped_truncation_fits_without_a_second_clamp() {
        let (mut wrapper, system) = fixed_width_system();
        for mut text in short_paragraphs(5) {
            text.push('b');
            let runs = generate_test_runs(&[text.len()]);
            for columns in 1usize..=4 {
                let width = px(6.) * columns;
                let rows = |value, styles: &[TextRun]| {
                    system
                        .shape_text(value, px(10.), styles, Some(width), None)
                        .unwrap()
                        .iter()
                        .map(|line| line.row_count())
                        .sum::<usize>()
                };
                let original = rows(text.clone().into(), &runs);
                for limit in 1..=3 {
                    let (result, styles) = wrapper.truncate_wrapped_line(
                        text.clone().into(),
                        width,
                        limit,
                        "…",
                        &runs,
                        TruncateFrom::End,
                    );
                    let case = format!("{text:?}, {columns} columns, {limit} rows: {result:?}");
                    if original <= limit {
                        assert_eq!(result.as_ref(), text, "{case}");
                    } else {
                        assert!(result.ends_with('…'), "{case}");
                        assert!(rows(result, &styles) <= limit, "{case}");
                    }
                }
            }
        }
    }

    #[test]
    fn wrapped_start_truncation_keeps_the_longest_fitting_suffix() {
        let (mut wrapper, _) = fixed_width_system();
        for (text, affix, expected) in [
            ("abcdefg", "", "bcdefg"),
            ("abcéx\nfgh", "…", "…éx\nfgh"),
            ("abcde\r\nfgh", "…", "…de\r\nfgh"),
            ("abc\ndef\nghi", "…", "…ef\nghi"),
            ("abcdefg\n", "…", "…fg\n"),
        ] {
            let runs = generate_test_runs(&[text.len()]);
            let (actual, styles) = wrapper.truncate_wrapped_line(
                text.into(),
                px(18.),
                2,
                affix,
                &runs,
                TruncateFrom::Start,
            );
            assert_eq!(actual, expected, "{text:?}");
            assert_eq!(
                styles.iter().map(|run| run.len).sum::<usize>(),
                actual.len()
            );
        }
    }

    #[test]
    fn wide_grapheme_in_clamped_start_ellipsis() {
        let (mut wrapper, _) = fixed_width_system();
        let grapheme = "🦀";
        let affix = "…";
        assert_eq!(wrapper.width_for_grapheme(grapheme), px(12.));
        assert_eq!(wrapper.width_for_grapheme(affix), px(6.));
        let runs = generate_test_runs(&[grapheme.len()]);
        for (width, expected) in [(12., grapheme), (11.9, affix), (9., affix), (6., affix)] {
            let (actual, styles) = wrapper.truncate_wrapped_line(
                grapheme.into(),
                px(width),
                2,
                affix,
                &runs,
                TruncateFrom::Start,
            );
            assert_eq!(actual, expected, "{width}px");
            assert_eq!(styles[0].len, expected.len());
        }

        let mut runs = generate_test_runs(&[2, grapheme.len(), 1]);
        runs[1].color = crate::rgb(0xff0000).into();
        runs[2].color = crate::rgb(0x0000ff).into();
        let (actual, styles, cuts) = wrapper.truncate_wrapped_line_with_cuts(
            "aa🦀b".into(),
            px(9.),
            3,
            affix,
            &runs,
            TruncateFrom::Start,
        );
        assert_eq!(actual, "…b");
        assert_eq!(cuts.len(), 1);
        assert_eq!(cuts[0], 0.."aa🦀".len());
        assert_eq!(
            styles.iter().map(|run| (run.len, run.color)).collect_vec(),
            [(affix.len(), runs[1].color), ("b".len(), runs[2].color)]
        );
    }

    #[test]
    fn wrapped_start_truncation_preserves_fractional_advances() {
        let (mut wrapper, _) = fixed_width_system();
        wrapper.char_widths.ascii[b'a' as usize] = Some(px(6.4));
        for text in ["aaaaa\naaaaa", "aaaaaa\naaaaa"] {
            let runs = generate_test_runs(&[text.len()]);
            let (actual, _) = wrapper.truncate_wrapped_line(
                text.into(),
                px(32.),
                2,
                "",
                &runs,
                TruncateFrom::Start,
            );
            assert_eq!(actual, "aaaaa\naaaaa");
        }
    }

    #[test]
    fn wrapped_start_truncation_preserves_full_rows_at_hard_breaks() {
        let (mut wrapper, _) = fixed_width_system();
        for text in ["abc\ndef", "abc\r\ndef"] {
            let runs = generate_test_runs(&[text.len()]);
            let (actual, styles) = wrapper.truncate_wrapped_line(
                text.into(),
                px(18.),
                2,
                "…",
                &runs,
                TruncateFrom::Start,
            );
            assert_eq!(actual, text);
            assert!(matches!(styles, Cow::Borrowed(_)));
        }
    }

    #[test]
    fn truncation_respects_hard_breaks() {
        let (mut wrapper, _) = fixed_width_system();
        for (text, limit, expected) in [
            ("abc", 0, ""),
            ("a\nb", 1, "a…"),
            ("ab\r\nc", 1, "ab…"),
            ("abc\ndef", 2, "abc\ndef"),
            ("abc\ndef\n", 2, "abc\ndef"),
            ("abc\n\ndef", 2, "abc…"),
            ("a\nbcde", 2, "a\nbc…"),
        ] {
            let runs = generate_test_runs(&[text.len()]);
            let (actual, styles) = wrapper.truncate_wrapped_line(
                text.into(),
                px(18.),
                limit,
                "…",
                &runs,
                TruncateFrom::End,
            );
            assert_eq!(actual, expected, "{text:?}");
            assert_eq!(
                styles.iter().map(|run| run.len).sum::<usize>(),
                actual.len()
            );
        }
    }

    fn assert_emergency_wrap_preserves_graphemes(wrapper: &mut LineWrapper) {
        use unicode_segmentation::UnicodeSegmentation;

        let mut failures = Vec::new();
        for cluster in ["e\u{301}", "か\u{3099}", "👍🏽", "🇯🇵", "👩\u{200d}💻"] {
            let cluster_width = wrapper.width_for_grapheme(cluster);
            let first = cluster.chars().next().expect("nonempty fixture");
            let first_width = wrapper.width_for_grapheme(first.encode_utf8(&mut [0; 4]));
            for text in [cluster.to_owned(), format!("x{cluster}y")] {
                let grapheme_boundaries: Vec<_> = text
                    .grapheme_indices(true)
                    .map(|(index, _)| index)
                    .chain(std::iter::once(text.len()))
                    .collect();
                assert!(
                    LineWrapper::break_indices(&text)
                        .all(|index| grapheme_boundaries.contains(&index)),
                    "UAX #14 boundary inside {text:?}"
                );
                let fragments = [LineFragment::text(&text)];
                let full_width = wrapper.width_for_text(&text);
                assert!(
                    wrapper
                        .wrap_line(&fragments, full_width + px(1.), IndentAdjustment::NoIndent)
                        .next()
                        .is_none()
                );
                for wrap_width in [
                    first_width - px(0.1),
                    first_width,
                    first_width + px(0.1),
                    cluster_width - px(0.1),
                    cluster_width,
                    cluster_width + px(0.1),
                ] {
                    let boundaries: Vec<_> = wrapper
                        .wrap_line(&fragments, wrap_width, IndentAdjustment::NoIndent)
                        .map(|boundary| boundary.ix)
                        .collect();
                    let split_fragments: Vec<_> = text
                        .split_inclusive(|_: char| true)
                        .map(LineFragment::text)
                        .collect();
                    let split_boundaries: Vec<_> = wrapper
                        .wrap_line(&split_fragments, wrap_width, IndentAdjustment::NoIndent)
                        .map(|boundary| boundary.ix)
                        .collect();
                    assert_eq!(
                        boundaries, split_boundaries,
                        "fragmentation changed {text:?}"
                    );
                    let invalid: Vec<_> = boundaries
                        .iter()
                        .copied()
                        .filter(|index| !grapheme_boundaries.contains(index))
                        .collect();
                    if !invalid.is_empty() {
                        failures.push(format!("text={text:?}, width={wrap_width:?}, cluster_width={cluster_width:?}, breaks={boundaries:?}, inside_grapheme={invalid:?}"));
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn test_emergency_wrap_preserves_graphemes() {
        assert_emergency_wrap_preserves_graphemes(&mut build_wrapper());
    }

    #[test]
    fn test_emergency_wrap_exact_boundaries() {
        let mut wrapper = build_wrapper();
        wrapper.char_widths.ascii.fill(Some(px(1.)));
        wrapper
            .char_widths
            .graphemes
            .insert("e\u{301}".into(), px(2.));

        for (text, width, adjustment, expected) in [
            (
                "xe\u{301}y",
                1.,
                IndentAdjustment::NoIndent,
                vec![Boundary::new(1, 0), Boundary::new(4, 0)],
            ),
            (
                "  xe\u{301}yze\u{301}q",
                5.,
                IndentAdjustment::SameIndent,
                vec![Boundary::new(6, 2), Boundary::new(8, 2)],
            ),
            (
                "  xe\u{301}yze\u{301}q",
                5.,
                IndentAdjustment::ExtraColumns(1),
                vec![
                    Boundary::new(6, 3),
                    Boundary::new(8, 3),
                    Boundary::new(11, 3),
                ],
            ),
        ] {
            let fragments = [LineFragment::text(text)];
            assert_eq!(
                wrapper
                    .wrap_line(&fragments, px(width), adjustment)
                    .collect::<Vec<_>>(),
                expected,
                "{text:?}, {adjustment:?}",
            );
        }
    }

    #[test]
    fn test_emergency_wrap_elements_and_graphemes() {
        let mut wrapper = build_wrapper();
        wrapper.char_widths.ascii.fill(Some(px(1.)));
        wrapper
            .char_widths
            .graphemes
            .insert("e\u{301}".into(), px(2.));

        for element_length in [1, 3, 32] {
            let fragments = [
                LineFragment::text("xe\u{301}"),
                LineFragment::element(px(4.), element_length),
                LineFragment::text("e\u{301}yz"),
            ];
            assert_eq!(
                wrapper
                    .wrap_line(&fragments, px(2.), IndentAdjustment::NoIndent)
                    .collect::<Vec<_>>(),
                vec![
                    Boundary::new(1, 0),
                    Boundary::new(4, 0),
                    Boundary::new(4 + element_length, 0),
                    Boundary::new(7 + element_length, 0),
                ],
                "element_length={element_length}",
            );
        }
    }

    fn generate_test_runs(input_run_len: &[usize]) -> Vec<TextRun> {
        input_run_len
            .iter()
            .map(|run_len| TextRun {
                len: *run_len,
                font: Font {
                    family: "Dummy".into(),
                    features: FontFeatures::default(),
                    fallbacks: None,
                    weight: FontWeight::default(),
                    style: FontStyle::Normal,
                },
                ..Default::default()
            })
            .collect()
    }

    #[test]
    fn test_wrap_line() {
        let mut wrapper = build_wrapper();

        assert_eq!(
            wrapper
                .wrap_line(
                    &[LineFragment::text("aa bbb cccc ddddd eeee")],
                    px(72.),
                    IndentAdjustment::default()
                )
                .collect::<Vec<_>>(),
            &[
                Boundary::new(7, 0),
                Boundary::new(12, 0),
                Boundary::new(18, 0)
            ],
        );
        assert_eq!(
            wrapper
                .wrap_line(
                    &[LineFragment::text("aaa aaaaaaaaaaaaaaaaaa")],
                    px(72.0),
                    IndentAdjustment::default()
                )
                .collect::<Vec<_>>(),
            &[
                Boundary::new(4, 0),
                Boundary::new(11, 0),
                Boundary::new(18, 0)
            ],
        );
        assert_eq!(
            wrapper
                .wrap_line(
                    &[LineFragment::text("     aaaaaaa")],
                    px(72.),
                    IndentAdjustment::default()
                )
                .collect::<Vec<_>>(),
            &[
                Boundary::new(7, 5),
                Boundary::new(9, 5),
                Boundary::new(11, 5),
            ]
        );
        assert_eq!(
            wrapper
                .wrap_line(
                    &[LineFragment::text("                            ")],
                    px(72.),
                    IndentAdjustment::default()
                )
                .collect::<Vec<_>>(),
            &[
                Boundary::new(7, 0),
                Boundary::new(14, 0),
                Boundary::new(21, 0)
            ]
        );
        assert_eq!(
            wrapper
                .wrap_line(
                    &[LineFragment::text("          aaaaaaaaaaaaaa")],
                    px(72.),
                    IndentAdjustment::default()
                )
                .collect::<Vec<_>>(),
            &[
                Boundary::new(7, 0),
                Boundary::new(14, 3),
                Boundary::new(18, 3),
                Boundary::new(22, 3),
            ]
        );

        // Test wrapping multiple text fragments
        assert_eq!(
            wrapper
                .wrap_line(
                    &[
                        LineFragment::text("aa bbb "),
                        LineFragment::text("cccc ddddd eeee")
                    ],
                    px(72.),
                    IndentAdjustment::default()
                )
                .collect::<Vec<_>>(),
            &[
                Boundary::new(7, 0),
                Boundary::new(12, 0),
                Boundary::new(18, 0)
            ],
        );

        // Test wrapping with a mix of text and element fragments
        assert_eq!(
            wrapper
                .wrap_line(
                    &[
                        LineFragment::text("aa "),
                        LineFragment::element(px(20.), 1),
                        LineFragment::text(" bbb "),
                        LineFragment::element(px(30.), 1),
                        LineFragment::text(" cccc")
                    ],
                    px(72.),
                    IndentAdjustment::default()
                )
                .collect::<Vec<_>>(),
            &[
                Boundary::new(5, 0),
                Boundary::new(9, 0),
                Boundary::new(11, 0)
            ],
        );

        // Test with element at the beginning and text afterward
        assert_eq!(
            wrapper
                .wrap_line(
                    &[
                        LineFragment::element(px(50.), 1),
                        LineFragment::text(" aaaa bbbb cccc dddd")
                    ],
                    px(72.),
                    IndentAdjustment::default()
                )
                .collect::<Vec<_>>(),
            &[
                Boundary::new(2, 0),
                Boundary::new(7, 0),
                Boundary::new(12, 0),
                Boundary::new(17, 0)
            ],
        );

        // Test with a large element that forces wrapping by itself
        assert_eq!(
            wrapper
                .wrap_line(
                    &[
                        LineFragment::text("short text "),
                        LineFragment::element(px(100.), 1),
                        LineFragment::text(" more text")
                    ],
                    px(72.),
                    IndentAdjustment::default()
                )
                .collect::<Vec<_>>(),
            &[
                Boundary::new(6, 0),
                Boundary::new(11, 0),
                Boundary::new(12, 0),
                Boundary::new(18, 0)
            ],
        );

        // Test with non-breaking glue characters
        assert_eq!(
            wrapper
                .wrap_line(
                    &[LineFragment::text("a\u{202F}b\u{00A0}c\u{2011}d e")],
                    px(72.0),
                    IndentAdjustment::default()
                )
                .collect::<Vec<_>>(),
            &[Boundary::new(12, 0),], // special chars above take up 3, 2 and 3 bytes, so boundary ends up at 12
        );
    }

    #[test]
    fn same_indent_leaves_room_for_text() {
        let (mut wrapper, _) = fixed_width_system();
        // Ten columns fit in a row.
        for (indent, expected) in [
            (8, vec![Boundary::new(10, 8), Boundary::new(12, 8)]),
            (9, vec![Boundary::new(10, 0)]),
            (10, vec![Boundary::new(10, 0)]),
        ] {
            let text = format!("{}abcdef", " ".repeat(indent));
            let actual = wrapper
                .wrap_line(
                    &[LineFragment::text(&text)],
                    px(60.),
                    IndentAdjustment::SameIndent,
                )
                .collect::<Vec<_>>();
            assert_eq!(actual, expected, "{indent} spaces");
        }
    }

    #[test]
    fn test_wrap_line_break_opportunities() {
        let mut wrapper = build_wrapper();
        for (text, fitting_prefix, expected_index) in [
            ("aaa required!", "aaa required", 4),
            ("aaa foo/bar", "aaa foo/", 8),
            ("aaa (hello)", "aaa (hello", 4),
            ("aaa αβγδε", "aaa αβγδ", 4),
            ("aaa a\u{a0}b", "aaa a\u{a0}", 4),
            ("aaa 你好！", "aaa 你好", 7),
        ] {
            let wrap_width = wrapper.width_for_text(fitting_prefix);
            assert_eq!(
                wrapper
                    .wrap_line(
                        &[LineFragment::text(text)],
                        wrap_width,
                        IndentAdjustment::default()
                    )
                    .collect::<Vec<_>>(),
                [Boundary::new(expected_index, 0)],
                "{text:?}",
            );
        }
    }

    #[test]
    fn test_truncation_preserves_graphemes() {
        let mut wrapper = build_wrapper();
        wrapper.char_widths.ascii.fill(Some(px(1.)));
        wrapper.char_widths.other.insert('…', px(1.));

        for cluster in [
            "e\u{301}",
            "か\u{3099}",
            "👍🏽",
            "🇯🇵",
            "👩\u{200d}💻",
            "\u{600}!",
        ] {
            let cluster_width = cluster.chars().count() as f32;
            wrapper
                .char_widths
                .graphemes
                .insert(cluster.into(), px(cluster_width));
            for (text, width, direction, expected) in [
                (format!("x{cluster}yz"), 3., TruncateFrom::End, "x…".into()),
                (
                    format!("yz{cluster}x"),
                    3.,
                    TruncateFrom::Start,
                    "…x".into(),
                ),
                (
                    format!("x{cluster}abcdefgh{cluster}y"),
                    5.,
                    TruncateFrom::Middle,
                    "x…y".into(),
                ),
                (
                    format!("a{cluster}zzzz"),
                    cluster_width + 3.,
                    TruncateFrom::End,
                    format!("a{cluster}…"),
                ),
                (
                    format!("zzzz{cluster}a"),
                    cluster_width + 3.,
                    TruncateFrom::Start,
                    format!("…{cluster}a"),
                ),
                (
                    cluster.repeat(12),
                    cluster_width * 3. + 1.,
                    TruncateFrom::Middle,
                    format!("{cluster}{cluster}…{cluster}"),
                ),
            ] {
                // Styling can split a cluster, but must not create a truncation opportunity.
                let lengths: Vec<_> = text.chars().map(char::len_utf8).collect();
                let runs = generate_test_runs(&lengths);
                let (result, result_runs) =
                    wrapper.truncate_line(text.clone().into(), px(width), "…", &runs, direction);
                assert_eq!(result.as_ref(), expected, "{text:?}, {direction:?}");
                assert_eq!(
                    result_runs.iter().map(|run| run.len).sum::<usize>(),
                    result.len(),
                );
            }

            for direction in [TruncateFrom::Start, TruncateFrom::End, TruncateFrom::Middle] {
                let runs = generate_test_runs(&[cluster.len()]);
                let (result, result_runs) =
                    wrapper.truncate_line(cluster.into(), px(1.), "…", &runs, direction);
                assert_eq!(result.as_ref(), "…", "{cluster:?}, {direction:?}");
                assert_eq!(
                    result_runs.iter().map(|run| run.len).sum::<usize>(),
                    result.len(),
                );
                let (result, _) =
                    wrapper.truncate_line(cluster.into(), px(cluster_width), "…", &runs, direction);
                assert_eq!(result.as_ref(), cluster);
            }

            for (text, width, expected) in [
                (format!("a\nx{cluster}yz"), 3., "a\nx…".into()),
                (format!("{cluster}x"), 1., format!("{cluster}x")),
            ] {
                let runs = generate_test_runs(&[text.len()]);
                let (result, _) = wrapper.truncate_wrapped_line(
                    text.clone().into(),
                    px(width),
                    2,
                    "…",
                    &runs,
                    TruncateFrom::End,
                );
                assert_eq!(result.as_ref(), expected, "{text:?}, {width}");
            }
        }
    }

    #[test]
    fn test_multiline_truncation_preserves_graphemes() {
        let mut wrapper = build_wrapper();
        wrapper.char_widths.ascii.fill(Some(px(1.)));
        wrapper.char_widths.other.insert('…', px(1.));
        wrapper
            .char_widths
            .graphemes
            .insert("e\u{301}".into(), px(2.));

        for (text, width, max_lines, expected) in [
            ("xe\u{301}yz", 2., 2, "x…"),
            ("abxe\u{301}", 2., 2, "abx…"),
            ("xe\u{301}", 1., 2, "x…"),
            ("e\u{301}x", 1., 2, "e\u{301}x"),
            ("xe\u{301}y", 2., 3, "xe\u{301}y"),
            ("x abcde", 4., 2, "x abc…"),
            ("abc\nxe\u{301}yz", 3., 2, "abc\nx…"),
            ("abc\r\nxe\u{301}yz", 3., 2, "abc\r\nx…"),
            ("abc\n\ne\u{301}xyz", 3., 3, "abc\n\ne\u{301}…"),
        ] {
            let lengths: Vec<_> = text.chars().map(char::len_utf8).collect();
            let runs = generate_test_runs(&lengths);
            let (result, result_runs) = wrapper.truncate_wrapped_line(
                text.into(),
                px(width),
                max_lines,
                "…",
                &runs,
                TruncateFrom::End,
            );
            assert_eq!(result.as_ref(), expected, "{text:?}, {width}, {max_lines}");
            assert_eq!(
                result_runs.iter().map(|run| run.len).sum::<usize>(),
                result.len(),
            );
        }
    }

    #[test]
    fn test_truncate_line_end() {
        let mut wrapper = build_wrapper();

        fn perform_test(
            wrapper: &mut LineWrapper,
            text: &'static str,
            expected: &'static str,
            ellipsis: &str,
        ) {
            let dummy_run_lens = vec![text.len()];
            let dummy_runs = generate_test_runs(&dummy_run_lens);
            let (result, dummy_runs) = wrapper.truncate_line(
                text.into(),
                px(220.),
                ellipsis,
                &dummy_runs,
                TruncateFrom::End,
            );
            assert_eq!(result, expected);
            assert_eq!(dummy_runs.first().unwrap().len, result.len());
        }

        perform_test(
            &mut wrapper,
            "aa bbb cccc ddddd eeee ffff gggg",
            "aa bbb cccc ddddd eeee",
            "",
        );
        perform_test(
            &mut wrapper,
            "aa bbb cccc ddddd eeee ffff gggg",
            "aa bbb cccc ddddd eee…",
            "…",
        );
        perform_test(
            &mut wrapper,
            "aa bbb cccc ddddd eeee ffff gggg",
            "aa bbb cccc dddd......",
            "......",
        );
        perform_test(
            &mut wrapper,
            "aa bbb cccc 🦀🦀🦀🦀🦀 eeee ffff gggg",
            "aa bbb cccc 🦀🦀🦀🦀…",
            "…",
        );
    }

    #[test]
    fn test_truncate_line_start() {
        let mut wrapper = build_wrapper();

        #[track_caller]
        fn perform_test(
            wrapper: &mut LineWrapper,
            text: &'static str,
            expected: &'static str,
            ellipsis: &str,
        ) {
            let dummy_run_lens = vec![text.len()];
            let dummy_runs = generate_test_runs(&dummy_run_lens);
            let (result, dummy_runs) = wrapper.truncate_line(
                text.into(),
                px(220.),
                ellipsis,
                &dummy_runs,
                TruncateFrom::Start,
            );
            assert_eq!(result, expected);
            assert_eq!(dummy_runs.first().unwrap().len, result.len());
        }

        perform_test(
            &mut wrapper,
            "aaaa bbbb cccc ddddd eeee fff gg",
            "cccc ddddd eeee fff gg",
            "",
        );
        perform_test(
            &mut wrapper,
            "aaaa bbbb cccc ddddd eeee fff gg",
            "…ccc ddddd eeee fff gg",
            "…",
        );
        perform_test(
            &mut wrapper,
            "aaaa bbbb cccc ddddd eeee fff gg",
            "......dddd eeee fff gg",
            "......",
        );
        perform_test(
            &mut wrapper,
            "aaaa bbbb cccc 🦀🦀🦀🦀🦀 eeee fff gg",
            "…🦀🦀🦀🦀 eeee fff gg",
            "…",
        );
    }

    #[test]
    fn test_truncate_multiple_runs_end() {
        let mut wrapper = build_wrapper();

        fn perform_test(
            wrapper: &mut LineWrapper,
            text: &'static str,
            expected: &str,
            run_lens: &[usize],
            result_run_len: &[usize],
            line_width: Pixels,
        ) {
            let dummy_runs = generate_test_runs(run_lens);
            let (result, dummy_runs) =
                wrapper.truncate_line(text.into(), line_width, "…", &dummy_runs, TruncateFrom::End);
            assert_eq!(result, expected);
            for (run, result_len) in dummy_runs.iter().zip(result_run_len) {
                assert_eq!(run.len, *result_len);
            }
        }
        // Case 0: Normal
        // Text: abcdefghijkl
        // Runs: Run0 { len: 12, ... }
        //
        // Truncate res: abcd… (truncate_at = 4)
        // Run res: Run0 { string: abcd…, len: 7, ... }
        perform_test(&mut wrapper, "abcdefghijkl", "abcd…", &[12], &[7], px(50.));
        // Case 1: Drop some runs
        // Text: abcdefghijkl
        // Runs: Run0 { len: 4, ... }, Run1 { len: 4, ... }, Run2 { len: 4, ... }
        //
        // Truncate res: abcdef… (truncate_at = 6)
        // Runs res: Run0 { string: abcd, len: 4, ... }, Run1 { string: ef…, len:
        // 5, ... }
        perform_test(
            &mut wrapper,
            "abcdefghijkl",
            "abcdef…",
            &[4, 4, 4],
            &[4, 5],
            px(70.),
        );
        // Case 2: Truncate at start of some run
        // Text: abcdefghijkl
        // Runs: Run0 { len: 4, ... }, Run1 { len: 4, ... }, Run2 { len: 4, ... }
        //
        // Truncate res: abcdefgh… (truncate_at = 8)
        // Runs res: Run0 { string: abcd, len: 4, ... }, Run1 { string: efgh, len:
        // 4, ... }, Run2 { string: …, len: 3, ... }
        perform_test(
            &mut wrapper,
            "abcdefghijkl",
            "abcdefgh…",
            &[4, 4, 4],
            &[4, 4, 3],
            px(90.),
        );
    }

    #[test]
    fn test_truncate_multiple_runs_start() {
        let mut wrapper = build_wrapper();

        #[track_caller]
        fn perform_test(
            wrapper: &mut LineWrapper,
            text: &'static str,
            expected: &str,
            run_lens: &[usize],
            result_run_len: &[usize],
            line_width: Pixels,
        ) {
            let dummy_runs = generate_test_runs(run_lens);
            let (result, dummy_runs) = wrapper.truncate_line(
                text.into(),
                line_width,
                "…",
                &dummy_runs,
                TruncateFrom::Start,
            );
            assert_eq!(result, expected);
            for (run, result_len) in dummy_runs.iter().zip(result_run_len) {
                assert_eq!(run.len, *result_len);
            }
        }
        // Case 0: Normal
        // Text: abcdefghijkl
        // Runs: Run0 { len: 12, ... }
        //
        // Truncate res: …ijkl (truncate_at = 9)
        // Run res: Run0 { string: …ijkl, len: 7, ... }
        perform_test(&mut wrapper, "abcdefghijkl", "…ijkl", &[12], &[7], px(50.));
        // Case 1: Drop some runs
        // Text: abcdefghijkl
        // Runs: Run0 { len: 4, ... }, Run1 { len: 4, ... }, Run2 { len: 4, ... }
        //
        // Truncate res: …ghijkl (truncate_at = 7)
        // Runs res: Run0 { string: …gh, len: 5, ... }, Run1 { string: ijkl, len:
        // 4, ... }
        perform_test(
            &mut wrapper,
            "abcdefghijkl",
            "…ghijkl",
            &[4, 4, 4],
            &[5, 4],
            px(70.),
        );
        // Case 2: Truncate at start of some run
        // Text: abcdefghijkl
        // Runs: Run0 { len: 4, ... }, Run1 { len: 4, ... }, Run2 { len: 4, ... }
        //
        // Truncate res: abcdefgh… (truncate_at = 3)
        // Runs res: Run0 { string: …, len: 3, ... }, Run1 { string: efgh, len:
        // 4, ... }, Run2 { string: ijkl, len: 4, ... }
        perform_test(
            &mut wrapper,
            "abcdefghijkl",
            "…efghijkl",
            &[4, 4, 4],
            &[3, 4, 4],
            px(90.),
        );
    }

    #[test]
    fn test_truncate_runs_preserves_affix_style() {
        let runs = [
            TextRun {
                len: 4,
                color: crate::Hsla::red(),
                ..Default::default()
            },
            TextRun {
                len: 4,
                color: crate::Hsla::blue(),
                ..Default::default()
            },
            TextRun {
                len: 4,
                color: crate::Hsla::green(),
                ..Default::default()
            },
        ];
        let red = crate::Hsla::red();
        let blue = crate::Hsla::blue();
        let green = crate::Hsla::green();
        for (removed, direction, affix, expected) in [
            (
                0..4,
                TruncateFrom::Start,
                "…",
                vec![(3, red), (4, blue), (4, green)],
            ),
            (6..12, TruncateFrom::End, "…", vec![(4, red), (5, blue)]),
            (
                8..12,
                TruncateFrom::End,
                "…",
                vec![(4, red), (4, blue), (3, green)],
            ),
            (
                4..8,
                TruncateFrom::Middle,
                "…",
                vec![(4, red), (3, blue), (4, green)],
            ),
            (2..10, TruncateFrom::Middle, "…", vec![(5, red), (2, green)]),
            (
                1..3,
                TruncateFrom::Middle,
                "…",
                vec![(4, red), (1, red), (4, blue), (4, green)],
            ),
            (4..8, TruncateFrom::Middle, "", vec![(4, red), (4, green)]),
            (0..12, TruncateFrom::Start, "…", vec![(3, green)]),
            (0..12, TruncateFrom::End, "…", vec![(3, red)]),
            (0..12, TruncateFrom::Middle, "…", vec![(3, red)]),
        ] {
            let result = truncate_runs(&runs, removed.clone(), affix, direction);
            assert_eq!(
                result
                    .iter()
                    .map(|run| (run.len, run.color))
                    .collect::<Vec<_>>(),
                expected,
                "{removed:?}, {direction:?}, {affix:?}",
            );
        }

        let single_run = TextRun {
            len: 12,
            color: red,
            ..Default::default()
        };
        assert_eq!(
            truncate_runs(
                std::slice::from_ref(&single_run),
                4..12,
                "…",
                TruncateFrom::End
            ),
            vec![TextRun {
                len: 7,
                ..single_run
            }],
        );
    }

    #[test]
    fn hard_lines_are_cut_like_one_line_at_a_time() {
        let (mut wrapper, system) = fixed_width_system();
        let text = SharedString::new("abcdefgh\nab\n\nабвгдежз\nabcdefghijkl");
        for run_lens in [vec![42], vec![1, 7, 5, 8, 21], vec![9, 4, 17, 12]] {
            let runs = run_lens
                .iter()
                .enumerate()
                .map(|(ix, &len)| TextRun {
                    len,
                    color: crate::hsla(ix as f32 / 10., 1., 0.5, 1.),
                    ..Default::default()
                })
                .collect_vec();
            assert_eq!(run_lens.iter().sum::<usize>(), text.len());
            let lines = system
                .shape_text(text.clone(), px(10.), &runs, None, None)
                .unwrap();
            for columns in 0..10 {
                let width = px(6.) * columns;
                for direction in [TruncateFrom::Start, TruncateFrom::End, TruncateFrom::Middle] {
                    for affix in ["…", ""] {
                        let (actual, actual_runs, actual_cuts) = wrapper.truncate_hard_lines(
                            &text,
                            &lines,
                            text.len(),
                            width,
                            affix,
                            &runs,
                            direction,
                        );

                        let mut expected = text.to_string();
                        let mut expected_runs = runs.clone();
                        let mut expected_cuts = Vec::new();
                        let mut line_end = text.len();
                        for line in lines.iter().rev() {
                            let line_start = line_end - line.text.len();
                            if let Some(cut) =
                                wrapper.truncation_range(&line.text, width, affix, direction)
                            {
                                let cut = line_start + cut.start..line_start + cut.end;
                                expected.replace_range(cut.clone(), affix);
                                expected_runs =
                                    truncate_runs(&expected_runs, cut.clone(), affix, direction);
                                expected_cuts.push(cut);
                            }
                            line_end = line_start.saturating_sub(1);
                        }
                        let context = format!("{run_lens:?}, {columns}, {direction:?}, {affix:?}");
                        assert_eq!(actual, expected, "{context}");
                        assert_eq!(&*actual_runs, &expected_runs, "{context}");
                        assert_eq!(&*actual_cuts, &expected_cuts, "{context}");
                    }
                }
            }
        }
    }

    // These seem to vary wildly based on the text system.
    #[cfg(target_os = "macos")]
    #[crate::test]
    fn test_wrap_shaped_line(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let text_system = WindowTextSystem::new(cx.text_system().clone());

            let normal = TextRun {
                len: 0,
                font: font("Helvetica"),
                color: Default::default(),
                underline: Default::default(),
                ..Default::default()
            };
            let bold = TextRun {
                len: 0,
                font: font("Helvetica").bold(),
                ..Default::default()
            };

            let text = "aa bbb cccc ddddd eeee".into();
            let lines = text_system
                .shape_text(
                    text,
                    px(16.),
                    &[
                        normal.with_len(4),
                        bold.with_len(5),
                        normal.with_len(6),
                        bold.with_len(1),
                        normal.with_len(7),
                    ],
                    Some(px(72.)),
                    None,
                )
                .unwrap();

            assert_eq!(
                lines[0].layout.wrap_boundaries(),
                &[
                    WrapBoundary {
                        run_ix: 0,
                        glyph_ix: 7
                    },
                    WrapBoundary {
                        run_ix: 0,
                        glyph_ix: 12
                    },
                    WrapBoundary {
                        run_ix: 0,
                        glyph_ix: 18
                    }
                ],
            );
        });
    }

    #[test]
    fn test_multiline_truncation_fits_within_wrapped_lines() {
        let mut wrapper = build_wrapper();

        // With Lilex at 16px, each char is 9.6px wide.
        // wrap_width = 72px fits ~7 chars per line.
        //
        // "aa bbbbbb cccccc dddddd eeee ffff" with wrap_width=72px wraps as:
        //   Line 1: "aa "       (28.8px, wraps because "bbbbbb" won't fit)
        //   Line 2: "bbbbbb "   (67.2px)
        //   Line 3: "cccccc "   (67.2px)
        //   ...
        //
        // truncate_wrapped_line should wrap first to find line 2 starts at
        // "bbbbbb...", then truncate only that line to fit with ellipsis.
        let text: &str = "aa bbbbbb cccccc dddddd eeee ffff";
        let wrap_width = px(72.);
        let max_lines: usize = 2;

        let runs = generate_test_runs(&[text.len()]);
        let (truncated, _) = wrapper.truncate_wrapped_line(
            text.into(),
            wrap_width,
            max_lines,
            "\u{2026}",
            &runs,
            TruncateFrom::End,
        );

        // The truncated text, when wrapped, must fit within max_lines lines.
        let wrap_count = wrapper
            .wrap_line(
                &[LineFragment::text(&truncated)],
                wrap_width,
                IndentAdjustment::default(),
            )
            .count();

        assert!(
            wrap_count < max_lines,
            "Truncated text '{}' wraps into {} visual lines, expected at most {}",
            truncated,
            wrap_count + 1,
            max_lines
        );

        // The truncated text should end with the ellipsis.
        assert!(
            truncated.ends_with('\u{2026}'),
            "Truncated text '{}' should end with ellipsis",
            truncated
        );
    }

    #[test]
    fn test_multiline_truncation_no_truncation_needed() {
        let mut wrapper = build_wrapper();

        // Text that fits in 2 lines shouldn't be truncated.
        // Line 1: "aa bbb " (67.2px), Line 2: "cccccc" (57.6px)
        let text: &str = "aa bbb cccccc";
        let wrap_width = px(72.);
        let max_lines: usize = 2;

        let runs = generate_test_runs(&[text.len()]);
        let (result, _) = wrapper.truncate_wrapped_line(
            text.into(),
            wrap_width,
            max_lines,
            "\u{2026}",
            &runs,
            TruncateFrom::End,
        );

        assert_eq!(
            result.as_ref(),
            text,
            "Text that fits should not be modified"
        );
    }

    #[test]
    fn test_multiline_truncation_three_lines() {
        let mut wrapper = build_wrapper();

        let text: &str = "aa bbb cccc ddddd eeee ffff gggg hhhh iiii jjjj";
        let wrap_width = px(72.);
        let max_lines: usize = 3;

        let runs = generate_test_runs(&[text.len()]);
        let (truncated, _) = wrapper.truncate_wrapped_line(
            text.into(),
            wrap_width,
            max_lines,
            "\u{2026}",
            &runs,
            TruncateFrom::End,
        );

        let wrap_count = wrapper
            .wrap_line(
                &[LineFragment::text(&truncated)],
                wrap_width,
                IndentAdjustment::default(),
            )
            .count();

        assert!(
            wrap_count < max_lines,
            "Truncated text '{}' wraps into {} visual lines, expected at most {}",
            truncated,
            wrap_count + 1,
            max_lines
        );

        assert!(
            truncated.ends_with('\u{2026}'),
            "Truncated text '{}' should end with ellipsis",
            truncated
        );
    }

    #[test]
    fn test_multiline_truncation_preserves_breaks_after_empty_lines() {
        let mut wrapper = build_wrapper();
        for prefix in ["", "\n", "\n\n", "hello\n\n"] {
            let text = format!("{prefix}aaa required! more words follow");
            let runs = generate_test_runs(&[text.len()]);
            let max_lines = prefix.bytes().filter(|byte| *byte == b'\n').count() + 2;
            let (truncated, _) = wrapper.truncate_wrapped_line(
                text.into(),
                px(72.),
                max_lines,
                "…",
                &runs,
                TruncateFrom::End,
            );
            assert_eq!(
                truncated.as_ref(),
                format!("{prefix}aaa {}…", &"required!"[..6]),
                "prefix: {prefix:?}",
            );
        }
    }

    #[test]
    fn test_multiline_truncation_with_newlines() {
        let mut wrapper = build_wrapper();

        // "hello\nworld foo bar baz" with line_clamp(2):
        // shape_text splits on \n, giving physical lines "hello" and
        // "world foo bar baz". The newline consumes line 1, so the
        // second physical line should be truncated on line 2.
        let text: &str = "hello\nworld foo bar baz";
        let wrap_width = px(72.);
        let max_lines: usize = 2;

        let runs = generate_test_runs(&[text.len()]);
        let (truncated, _) = wrapper.truncate_wrapped_line(
            text.into(),
            wrap_width,
            max_lines,
            "\u{2026}",
            &runs,
            TruncateFrom::End,
        );

        // The newline should be preserved.
        let parts: Vec<&str> = truncated.splitn(2, '\n').collect();
        assert_eq!(
            parts.len(),
            2,
            "Newline should be preserved: '{}'",
            truncated
        );
        assert_eq!(parts[0], "hello");

        // The second line should fit within wrap_width and end with ellipsis.
        let second_line_width = wrapper.width_for_text(parts[1]);
        assert!(
            second_line_width <= wrap_width,
            "Second line '{}' ({}px) exceeds wrap_width ({}px)",
            parts[1],
            second_line_width,
            wrap_width
        );
        assert!(
            truncated.ends_with('\u{2026}'),
            "Should end with ellipsis: '{}'",
            truncated
        );
    }

    #[test]
    fn test_multiline_truncation_newline_on_last_line() {
        let mut wrapper = build_wrapper();

        // "hello\nworld\nmore" with line_clamp(2):
        // Line 1: "hello", Line 2: "world" — but there's a third line,
        // so line 2 should be truncated with ellipsis.
        let text: &str = "hello\nworld\nmore";
        let wrap_width = px(72.);
        let max_lines: usize = 2;

        let runs = generate_test_runs(&[text.len()]);
        let (truncated, _) = wrapper.truncate_wrapped_line(
            text.into(),
            wrap_width,
            max_lines,
            "\u{2026}",
            &runs,
            TruncateFrom::End,
        );

        let parts: Vec<&str> = truncated.splitn(2, '\n').collect();
        assert_eq!(parts[0], "hello");
        assert!(
            truncated.ends_with('\u{2026}'),
            "Should end with ellipsis since there's more content: '{}'",
            truncated
        );
    }

    #[test]
    fn test_truncate_line_middle() {
        let mut wrapper = build_wrapper();

        // No truncation when text fits within a very wide budget.
        let short_text = "hello world";
        let runs = generate_test_runs(&[short_text.len()]);
        let (result, result_runs) = wrapper.truncate_line(
            short_text.into(),
            px(10000.),
            "…",
            &runs,
            TruncateFrom::Middle,
        );
        assert_eq!(result.as_ref(), short_text);
        assert_eq!(result_runs.len(), 1);
        assert_eq!(result_runs[0].len, short_text.len());

        // Basic middle truncation: long string with px(100.) budget.
        let long_text = "abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz";
        let runs = generate_test_runs(&[long_text.len()]);
        let (result, _result_runs) =
            wrapper.truncate_line(long_text.into(), px(100.), "…", &runs, TruncateFrom::Middle);
        assert!(
            result.contains('…'),
            "Middle-truncated result should contain '…', got: '{}'",
            result
        );
        assert!(
            result.chars().count() < long_text.chars().count(),
            "Middle-truncated result should be shorter than original"
        );
        assert_eq!(
            result.chars().next(),
            long_text.chars().next(),
            "Result should start with the same first character as original"
        );
        assert_eq!(
            result.chars().last(),
            long_text.chars().last(),
            "Result should end with the same last character as original"
        );

        // Degenerate case: budget so narrow that middle truncation cannot find a valid split.
        // Still show the truncation affix instead of returning the original overflowing text.
        let text = "abcdef";
        let runs = generate_test_runs(&[text.len()]);
        let (result, result_runs) =
            wrapper.truncate_line(text.into(), px(1.), "…", &runs, TruncateFrom::Middle);
        assert_eq!(result.as_ref(), "…");
        assert_eq!(result_runs.len(), 1);
        assert_eq!(result_runs[0].len, "…".len());

        // Run adjustment correctness: multiple runs across the string.
        // Verify that the returned runs' lengths sum to result.len().
        let multi_run_text = "abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz";
        let run_lens = [20, 20, multi_run_text.len() - 40];
        let runs = generate_test_runs(&run_lens);
        let (result, result_runs) = wrapper.truncate_line(
            multi_run_text.into(),
            px(100.),
            "…",
            &runs,
            TruncateFrom::Middle,
        );
        let total_run_len: usize = result_runs.iter().map(|r| r.len).sum();
        assert_eq!(
            total_run_len,
            result.len(),
            "Sum of run lengths ({}) should equal result byte length ({})",
            total_run_len,
            result.len()
        );
    }

    #[test]
    fn test_multiline_truncation_trailing_newline() {
        let mut wrapper = build_wrapper();

        // "hello\nworld\n" with line_clamp(2):
        // The trailing newline has no content after it, so no ellipsis.
        let text: &str = "hello\nworld\n";
        let wrap_width = px(72.);
        let max_lines: usize = 2;

        let runs = generate_test_runs(&[text.len()]);
        let (result, _) = wrapper.truncate_wrapped_line(
            text.into(),
            wrap_width,
            max_lines,
            "\u{2026}",
            &runs,
            TruncateFrom::End,
        );

        assert!(
            !result.ends_with('\u{2026}'),
            "Trailing newline with no content should not add ellipsis: '{}'",
            result
        );
    }

    #[test]
    fn test_multiline_truncation_newline_fits_exactly() {
        let mut wrapper = build_wrapper();

        // "hello\nworld" with line_clamp(2):
        // Exactly 2 lines, no truncation needed.
        let text: &str = "hello\nworld";
        let wrap_width = px(72.);
        let max_lines: usize = 2;

        let runs = generate_test_runs(&[text.len()]);
        let (result, _) = wrapper.truncate_wrapped_line(
            text.into(),
            wrap_width,
            max_lines,
            "\u{2026}",
            &runs,
            TruncateFrom::End,
        );

        assert_eq!(
            result.as_ref(),
            text,
            "Text that fits exactly should not be modified: '{}'",
            result
        );
    }

    #[test]
    fn test_extra_columns_overflow_guard() {
        let mut wrapper = build_wrapper();
        let space_width = wrapper.width_for_grapheme(" ");

        // 6 spaces indent, wrap width 10 columns.
        let text = "      ab cd ef gh";
        let wrap_width = space_width * 10.0;

        // When base_indent + extra overflows wrap width (6 + 8 + 2 > 10),
        // indent must fall back to 0 instead of degrading to one character per row.
        //
        // Expected wrapped lines (10 columns):
        //   |      ab  |  (row 0: 6 spaces + "ab ", len 9)
        //   |cd ef gh  |  (row 1: 0 indent + "cd ef gh", len 8)
        assert_eq!(
            wrapper
                .wrap_line(
                    &[LineFragment::text(text)],
                    wrap_width,
                    IndentAdjustment::ExtraColumns(8),
                )
                .collect::<Vec<_>>(),
            &[Boundary::new(9, 0)]
        );

        // When base_indent + extra fits within wrap width (6 + 2 + 2 <= 10),
        // the extra indent is applied and not clamped.
        // Spaces count toward the width, so the separators occupy their own rows
        // rather than overflowing the preceding row or splitting the following word.
        //
        // Expected wrapped lines (10 columns):
        //   |      ab  |  (row 0: 6 spaces + "ab ", len 9)
        //   |        cd|  (row 1: 8 spaces + "cd", len 10)
        //   |          |  (row 2: 8 spaces + " ", len 9)
        //   |        ef|  (row 3: 8 spaces + "ef", len 10)
        //   |          |  (row 4: 8 spaces + " ", len 9)
        //   |        gh|  (row 5: 8 spaces + "gh", len 10)
        assert_eq!(
            wrapper
                .wrap_line(
                    &[LineFragment::text(text)],
                    wrap_width,
                    IndentAdjustment::ExtraColumns(2),
                )
                .collect::<Vec<_>>(),
            &[
                Boundary::new(9, 8),
                Boundary::new(11, 8),
                Boundary::new(12, 8),
                Boundary::new(14, 8),
                Boundary::new(15, 8),
            ]
        );

        // When text contains full-width (two-column) glyphs, reserving headroom for a
        // two-column character (candidate + 2 > wrap_width) ensures that candidate
        // indents leaving only 1 column cannot accept the indent and overflow.
        //
        // 1 space indent, wrap width 10 columns.
        // " 🦀🦀🦀🦀🦀🦀🦀🦀" with extra=8 (extra_two with tab_size=4):
        // candidate = 1 + 8 = 9.
        // With +2 headroom (9 + 2 > 10), indent falls back to 0.
        //
        // Expected wrapped lines (10 columns):
        //   | 🦀🦀🦀🦀 |  (row 0: 1 space + 4 two-column glyphs, 9 cols)
        //   |🦀🦀🦀🦀  |  (row 1: 0 indent + 4 two-column glyphs, 8 cols)
        let full_width_text = " 🦀🦀🦀🦀🦀🦀🦀🦀";
        assert_eq!(
            wrapper
                .wrap_line(
                    &[LineFragment::text(full_width_text)],
                    wrap_width,
                    IndentAdjustment::ExtraColumns(8),
                )
                .collect::<Vec<_>>(),
            &[Boundary::new(17, 0)]
        );

        // When the carried suffix fits within wrap width alongside extra indent
        // (1 indent + 9 carried suffix = 10 <= 10), the extra indent is applied.
        //
        // Expected wrapped lines (10 columns):
        //   |a         |  (row 0: "a ", len 2)
        //   | abcdefghi|  (row 1: 1 indent + "abcdefghi", len 10)
        assert_eq!(
            wrapper
                .wrap_line(
                    &[LineFragment::text("a abcdefghi")],
                    wrap_width,
                    IndentAdjustment::ExtraColumns(1),
                )
                .collect::<Vec<_>>(),
            &[Boundary::new(2, 1)]
        );

        // When extra indent exceeds wrap width by even 1 column
        // (2 indent + 9 carried suffix = 11 > 10), indent falls back to 0.
        //
        // Expected wrapped lines (10 columns):
        //   |a         |  (row 0: "a ", len 2)
        //   |abcdefghi |  (row 1: 0 indent + "abcdefghi", len 9)
        assert_eq!(
            wrapper
                .wrap_line(
                    &[LineFragment::text("a abcdefghi")],
                    wrap_width,
                    IndentAdjustment::ExtraColumns(2),
                )
                .collect::<Vec<_>>(),
            &[Boundary::new(2, 0)]
        );

        // When text wraps at an earlier word boundary, the carried suffix
        // must be accounted for so indent + carried_suffix <= wrap_width.
        //
        // "a abcdefghij" with wrap_width 10 columns, ExtraColumns(8):
        // candidate = 0 + 8 = 8.
        // carried suffix = "abcdefghi" (9 columns).
        // 8 indent + 9 carried suffix = 17 > 10, so indent falls back to 0.
        //
        // Expected wrapped lines (10 columns):
        //   |a         |  (row 0: "a ", len 2)
        //   |abcdefghij|  (row 1: 0 indent + "abcdefghij", len 10)
        let carried_text = "a abcdefghij";
        assert_eq!(
            wrapper
                .wrap_line(
                    &[LineFragment::text(carried_text)],
                    wrap_width,
                    IndentAdjustment::ExtraColumns(8),
                )
                .collect::<Vec<_>>(),
            &[Boundary::new(2, 0)]
        );

        // When a wider inline element is encountered after the first wrap,
        // the overflow guard must evaluate whether the element fits with the extra indent.
        // If text continues after the element row and wraps again, subsequent continuation
        // lines resume the extra indent if their carried content fits.
        //
        // "abcdefghijk " followed by an 8-column element and "z 12":
        // Row 0: "abcdefghij" (len 10)
        // Row 1: "k " (2 cols) with 8 indent (len 10)
        // Row 2: element (8 cols) cannot fit with 8 indent (8 + 8 = 16 > 10),
        //        so indent falls back to 0. Element (8 cols) + "z " (2 cols) = len 10.
        // Row 3: "12" (2 cols) fits with 8 indent (8 + 2 = 10 <= 10).
        //
        // Expected wrapped lines (10 columns):
        //   |abcdefghij|  (row 0: 10 cols)
        //   |        k |  (row 1: 8 indent + "k ", len 10)
        //   |[ELEMENT]z|  (row 2: 0 indent + [ELEMENT (8)] + "z ", len 10)
        //   |        12|  (row 3: 8 indent + "12", len 10)
        let element_fragments = [
            LineFragment::text("abcdefghijk "),
            LineFragment::element(space_width * 8.0, 1),
            LineFragment::text("z 12"),
        ];
        assert_eq!(
            wrapper
                .wrap_line(
                    &element_fragments,
                    wrap_width,
                    IndentAdjustment::ExtraColumns(8),
                )
                .collect::<Vec<_>>(),
            &[
                Boundary::new(10, 8),
                Boundary::new(12, 0),
                Boundary::new(15, 8),
            ]
        );

        // A line of only whitespace wrapping before any non-whitespace character
        // must not have extra columns added to subsequent rows.
        let spaces = "                    "; // 20 spaces
        assert_eq!(
            wrapper
                .wrap_line(
                    &[LineFragment::text(spaces)],
                    wrap_width,
                    IndentAdjustment::ExtraColumns(8),
                )
                .collect::<Vec<_>>(),
            &[Boundary::new(10, 0)]
        );

        // When leading whitespace wraps before the first non-whitespace character,
        // base_indent should reflect the leading whitespace on the row where non-whitespace begins.
        // 14 spaces followed by "ab cd ef gh", wrap width 10:
        // Row 0: 10 spaces (len 10) -> wraps at ix 10 with indent 0
        // Row 1: 4 spaces + "ab cd" (len 9) -> wraps at ix 20
        //        base_indent is 14 - 10 = 4.
        //        With ExtraColumns(2), candidate = 4 + 2 = 6. 6 + 2 (headroom) = 8 <= 10.
        //        Row 2 and subsequent rows get indent 6.
        let multiline_indent_text = "              ab cd ef gh";
        assert_eq!(
            wrapper
                .wrap_line(
                    &[LineFragment::text(multiline_indent_text)],
                    wrap_width,
                    IndentAdjustment::ExtraColumns(2),
                )
                .collect::<Vec<_>>(),
            &[
                Boundary::new(10, 0),
                Boundary::new(20, 6),
                Boundary::new(23, 6),
            ]
        );

        // Keep the preferred break before the final "a" at byte 20, even
        // though "a" plus the 10-column element overflows with zero indent.
        // Retry the same element on that row and wrap before it at byte 21.
        let oversized_suffix_fragments = [
            LineFragment::text("aaaaaaaaaaaaaaaaaaa a"),
            LineFragment::element(space_width * 10.0, 1),
        ];
        assert_eq!(
            wrapper
                .wrap_line(
                    &oversized_suffix_fragments,
                    wrap_width,
                    IndentAdjustment::ExtraColumns(2),
                )
                .collect::<Vec<_>>(),
            &[
                Boundary::new(10, 2),
                Boundary::new(18, 2),
                Boundary::new(20, 0),
                Boundary::new(21, 0),
            ]
        );

        assert_eq!(
            wrapper
                .wrap_line(
                    &[LineFragment::text("  aaaaaaaa")],
                    space_width * 4.0,
                    IndentAdjustment::ExtraColumns(u32::MAX),
                )
                .collect::<Vec<_>>(),
            &[Boundary::new(4, 0), Boundary::new(8, 0)]
        );
    }
}
