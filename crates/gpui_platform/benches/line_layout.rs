//! Text layout cache hits, paragraph reflow, mixed-script lines, warm text frames and coordinate queries.
use gpui::{
    BenchAppContext, Context, IntoElement, Render, SharedString, Styled, TextAlign, TextRun,
    UnderlineStyle, VisualCaretDirection, Window, WindowTextSystem, WrapAffinity, WrappedLine,
    canvas, font, point, px, rgb, size,
};
use std::{fmt, hint::black_box, rc::Rc, sync::Arc};

#[gpui::bench(inputs = ["plain", "wrapped"], input_name = "hits", group = "LineLayout")]
fn cache_hits(case: &&str, cx: &mut BenchAppContext) {
    let system = cx.read(|app| app.text_system().clone());
    let text = SharedString::new("Repeated label");
    let runs = [TextRun {
        len: text.len(),
        font: font("Menlo"),
        ..Default::default()
    }];
    let wrapped = *case == "wrapped";
    let batch = || {
        // Bound the lifetime of the per-frame use lists, including their teardown.
        let window = WindowTextSystem::new(system.clone());
        let line = window.layout_line(&text, px(12.), &runs, None);
        if wrapped {
            let shape = || {
                window
                    .shape_text(text.clone(), px(12.), &runs, Some(px(60.)), None)
                    .unwrap()
            };
            let first = shape();
            for _ in 0..1024 {
                black_box(shape());
            }
            assert!(!first[0].wrap_boundaries().is_empty());
            assert!(Arc::ptr_eq(&line, &first[0].unwrapped_layout));
        } else {
            for _ in 0..1024 {
                black_box(window.layout_line(&text, px(12.), &runs, None));
            }
            assert!(Arc::ptr_eq(
                &line,
                &window.layout_line(&text, px(12.), &runs, None)
            ));
        }
    };
    batch();
    cx.bench_iter(|_| batch());
}

/// Shapes a text whose hard lines are all cached, as when an element measures it again.
#[gpui::bench(inputs = [16usize, 256], input_name = "hard_lines", group = "LineLayout")]
fn hard_lines(count: &usize, cx: &mut BenchAppContext) {
    let window = WindowTextSystem::new(cx.read(|app| app.text_system().clone()));
    let text = SharedString::from(
        (0..*count)
            .map(|i| format!("{i:03} the quick brown fox jumps over the lazy dog"))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    let runs = [TextRun {
        len: text.len(),
        font: font("Menlo"),
        ..Default::default()
    }];
    let shape = || {
        window
            .shape_text(text.clone(), px(12.), &runs, Some(px(600.)), None)
            .unwrap()
    };
    let first = shape();
    assert_eq!(first.len(), *count);
    cx.bench_iter(|_| {
        let lines = black_box(shape());
        assert!(Arc::ptr_eq(
            &first[count - 1].unwrapped_layout,
            &lines[count - 1].unwrapped_layout
        ));
    });
}

#[gpui::bench(inputs = ["ascii", "accented", "combining", "cjk", "cold-ascii", "cold-accented", "cold-combining", "cold-cjk", "cold-label", "cold-arabic", "cold-hebrew"], input_name = "reflow", group = "LineLayout")]
fn reflow(case: &&str, cx: &mut BenchAppContext) {
    let system = cx.read(|app| app.text_system().clone());
    let cold = case.starts_with("cold-");
    let word = match case.trim_start_matches("cold-") {
        "label" => "Repeated label",
        "ascii" => "cafe au lait ",
        "accented" => "café au lait ",
        "combining" => "cafe\u{301} au lait ",
        "cjk" => "春眠不覺曉處處聞啼鳥夜來風",
        "arabic" => "مَرْحَبًا بِالْعَالَمِ ",
        "hebrew" => "שלום לכולם ",
        _ => unreachable!(),
    };
    let text = SharedString::from(word.repeat(if *case == "cold-label" { 1 } else { 256 }));
    let runs = [TextRun {
        len: text.len(),
        font: font("Menlo"),
        ..Default::default()
    }];
    let batch = || {
        let window = WindowTextSystem::new(system.clone());
        if cold {
            let lines = window
                .shape_text(text.clone(), px(12.), &runs, Some(px(320.)), None)
                .unwrap();
            assert_eq!(lines[0].len(), text.len());
            assert_eq!(lines[0].wrap_boundaries().is_empty(), *case == "cold-label");
            black_box(lines);
            return;
        }
        let line = window.layout_line(&text, px(12.), &runs, None);
        let mut previous = usize::MAX;
        for i in 0..32 {
            let width = px(320. + i as f32 * 16.);
            let lines = window
                .shape_text(text.clone(), px(12.), &runs, Some(width), None)
                .unwrap();
            assert_eq!(lines.len(), 1);
            assert!(Arc::ptr_eq(&line, &lines[0].unwrapped_layout));
            let breaks = lines[0].wrap_boundaries().len();
            assert!(breaks > 0 && breaks <= previous);
            previous = breaks;
            black_box(lines);
        }
    };
    batch();
    cx.bench_iter(|_| batch());
}

#[gpui::bench(inputs = ["message", "rtl", "ltr", "marks"], input_name = "reflow_bidi", group = "LineLayout")]
fn reflow_bidi(case: &&str, cx: &mut BenchAppContext) {
    let (unit, copies) = match *case {
        "message" => ("מחיר המוצר הוא 100 שקלים בלבד עד סוף החודש", 1),
        "rtl" => ("שלום לכולם 1234 שלום לכולם  ", 96),
        "ltr" => ("Before אבגדה after 12 items  ", 96),
        "marks" => ("مَرْحَبًا بِالْعَالَمِ 1234  ", 96),
        _ => unreachable!(),
    };
    let system = cx.read(|app| app.text_system().clone());
    let text = SharedString::from(unit.repeat(copies));
    let runs = [TextRun {
        len: text.len(),
        font: font("Menlo"),
        ..Default::default()
    }];
    let batch = || {
        let window = WindowTextSystem::new(system.clone());
        let source = window.layout_line(&text, px(16.), &runs, None);
        for step in 0..32 {
            let width = px(80. + step as f32 * if copies == 1 { 2. } else { 16. });
            let shaped = window
                .shape_text(text.clone(), px(16.), &runs, Some(width), None)
                .unwrap();
            assert!(shaped[0].row_count() > 1);
            assert!(!Arc::ptr_eq(&source, &shaped[0].unwrapped_layout));
            black_box(shaped);
        }
        assert!(Arc::ptr_eq(
            &source,
            &window.layout_line(&text, px(16.), &runs, None)
        ));
    };
    batch();
    cx.bench_iter(|_| batch());
}

/// 10,000 distinct chat lines in four scripts, each shaped at three widths. `cold`
/// starts from an empty cache; `warm` repeats lines the cache already holds. `rewrap`
/// ends a frame after each pass and alternates between two sets of widths, so every
/// pass wraps already shaped lines at widths the cache no longer holds.
#[gpui::bench(inputs = ["cold", "warm", "rewrap"], input_name = "mixed_scripts", group = "LineLayout")]
fn mixed_scripts(case: &&str, cx: &mut BenchAppContext) {
    const SCRIPTS: [&str; 4] = [
        "the quick brown fox jumps over the lazy dog",
        "مرحبا بالعالم هذه رسالة طويلة للالتفاف",
        "春眠不覺曉處處聞啼鳥夜來風雨聲花落知多少",
        "👩‍👩‍👧 🇮🇹 👍🏽 🎉 emoji between words 🚀",
    ];
    let system = cx.read(|app| app.text_system().clone());
    let lines = (0..10_000)
        .map(|i| SharedString::from(format!("{i} {}", SCRIPTS[i % SCRIPTS.len()])))
        .collect::<Vec<_>>();
    const WIDTHS: [[f32; 3]; 2] = [[120., 240., 480.], [150., 300., 360.]];
    let shape = |window: &WindowTextSystem, widths: [f32; 3]| {
        for text in &lines {
            let runs = [TextRun {
                len: text.len(),
                font: font("Menlo"),
                ..Default::default()
            }];
            for width in widths {
                black_box(
                    window
                        .shape_text(text.clone(), px(12.), &runs, Some(px(width)), None)
                        .unwrap(),
                );
            }
        }
    };
    match *case {
        "cold" => {
            cx.bench_iter(|_| shape(&WindowTextSystem::new(system.clone()), WIDTHS[0]));
        }
        "warm" => {
            let window = WindowTextSystem::new(system.clone());
            shape(&window, WIDTHS[0]);
            cx.bench_iter(|_| shape(&window, WIDTHS[0]));
        }
        "rewrap" => {
            // Only a window can end a frame outside `gpui`.
            let mut window = cx.add_empty_window();
            let text_system = window.update(|window, _| window.text_system().clone());
            let first_line = |width| {
                let runs = [TextRun {
                    len: lines[0].len(),
                    font: font("Menlo"),
                    ..Default::default()
                }];
                let shaped = text_system
                    .shape_text(lines[0].clone(), px(12.), &runs, Some(px(width)), None)
                    .unwrap();
                shaped[0].unwrapped_layout.clone()
            };
            shape(&text_system, WIDTHS[0]);
            let shaped = Arc::downgrade(&first_line(WIDTHS[0][0]));
            window.update(|window, cx| window.draw(cx).clear(cx));
            assert!(std::ptr::eq(
                shaped.as_ptr(),
                Arc::as_ptr(&first_line(WIDTHS[1][0]))
            ));
            let mut pass = 0;
            cx.bench_iter(|_| {
                pass += 1;
                shape(&text_system, WIDTHS[pass % 2]);
                window.update(|window, cx| window.draw(cx).clear(cx));
            });
            window.update(|window, _| window.remove_window());
        }
        _ => unreachable!(),
    }
}

fn shape(
    window: &Window,
    len: usize,
    decorated: bool,
    wrap_width: Option<gpui::Pixels>,
) -> WrappedLine {
    let text = "abcdefgh".repeat(len / 8);
    let run = TextRun {
        len: if decorated { 8 } else { len },
        font: font("Menlo"),
        color: rgb(0x444444).into(),
        ..Default::default()
    };
    let runs = if decorated {
        (0..len / 8)
            .map(|i| {
                if i % 2 == 0 {
                    TextRun {
                        color: rgb(0x2244aa).into(),
                        background_color: Some(rgb(0xeeeeff).into()),
                        underline: Some(UnderlineStyle {
                            thickness: px(1.),
                            ..Default::default()
                        }),
                        ..run.clone()
                    }
                } else {
                    run.clone()
                }
            })
            .collect()
    } else {
        vec![run]
    };
    let line = window
        .text_system()
        .shape_text(text.into(), px(12.), &runs, wrap_width, None)
        .unwrap()
        .remove(0);
    assert_eq!(
        line.runs().iter().map(|r| r.glyphs.len()).sum::<usize>(),
        len
    );
    assert_eq!(line.wrap_boundaries().is_empty(), wrap_width.is_none());
    line
}

struct CachedLabels {
    labels: Rc<[SharedString]>,
    run: TextRun,
    first: Rc<std::cell::OnceCell<Vec<std::sync::Weak<gpui::LineLayout>>>>,
    renders: usize,
}

impl Render for CachedLabels {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.renders += 1;
        let labels = self.labels.clone();
        let runs = [self.run.clone()];
        let first = self.first.clone();
        canvas(
            move |_, window, _| {
                let text = window.text_system();
                let layouts = labels
                    .iter()
                    .map(|label| text.layout_line(label, px(12.), &runs, None));
                if first.get().is_none() {
                    // Сильные ссылки удержали бы строки даже при потере истории.
                    assert!(
                        first
                            .set(layouts.map(|line| Arc::downgrade(&line)).collect())
                            .is_ok()
                    );
                } else {
                    layouts.for_each(drop);
                }
            },
            |_, _, _, _| {},
        )
        .size_full()
    }
}

struct LabelsParent {
    labels: gpui::Entity<CachedLabels>,
    redraw: bool,
    renders: usize,
}

impl Render for LabelsParent {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.renders += 1;
        if self.redraw && self.renders > 1 {
            gpui::App::notify(cx, self.labels.entity_id());
        }
        self.labels
            .clone()
            .cached(gpui::StyleRefinement::default().size(px(64.)))
    }
}

fn label_frames(count: usize, redraw: bool, cx: &mut BenchAppContext) {
    use gpui::AppContext;

    let mut window = cx.add_empty_window();
    let labels: Rc<[SharedString]> = (0..count)
        .map(|index| SharedString::from(format!("line {index:04}")))
        .collect();
    let run = TextRun {
        len: labels[0].len(),
        font: font("IBM Plex Sans"),
        ..Default::default()
    };
    let parent = window.update(|window, cx| {
        let labels = cx.new(|_| CachedLabels {
            labels,
            run,
            first: Rc::default(),
            renders: 0,
        });
        window.replace_root(cx, |_, _| LabelsParent {
            labels,
            redraw,
            renders: 0,
        })
    });
    let mut frames = 0;
    let mut draw = || {
        window.update(|window, cx| window.draw(cx).clear(cx));
        frames += 1;
    };
    draw();
    draw();
    cx.bench_iter(|_| draw());
    window.update(|window, cx| {
        let parent = parent.read(cx);
        let labels = parent.labels.read(cx);
        assert_eq!(parent.renders, frames);
        assert_eq!(labels.renders, if redraw { frames } else { 1 });
        let first = labels.first.get().unwrap();
        assert_eq!(first.len(), count);
        assert!(first.iter().all(|line| line.strong_count() > 0));
        window.remove_window();
    });
}

#[gpui::bench(inputs = [64usize, 512, 4096], input_name = "replay", group = "LayoutReplay")]
fn replay_labels(count: &usize, cx: &mut BenchAppContext) {
    label_frames(*count, false, cx);
}

#[gpui::bench(inputs = [64usize, 512, 4096], input_name = "redraw", group = "LayoutReplay")]
fn redraw_labels(count: &usize, cx: &mut BenchAppContext) {
    label_frames(*count, true, cx);
}

struct TextFrame {
    line: Rc<WrappedLine>,
    renders: usize,
}

impl Render for TextFrame {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.renders += 1;
        let line = self.line.clone();
        canvas(
            |_, _, _| {},
            move |_, _, window, cx| {
                for i in 0..if line.len() == 16 { 400 } else { 1 } {
                    let origin = point(px((i % 10) as f32 * 128.), px((i / 10) as f32 * 18.));
                    line.paint_background(origin, px(18.), TextAlign::Left, None, window, cx)
                        .unwrap();
                    line.paint(origin, px(18.), TextAlign::Left, None, window, cx)
                        .unwrap();
                }
            },
        )
        .size_full()
    }
}

fn frames() -> Vec<&'static str> {
    vec!["labels", "wrapped", "decorated", "clipped"]
}

#[gpui::bench(inputs = frames(), input_name = "frame", group = "LineLayout", fps = 120)]
fn paint(case: &&str, cx: &mut BenchAppContext) {
    let mut window = cx.add_empty_window();
    window.simulate_resize(size(px(1280.), px(800.)));
    let (len, wrap_width) = match *case {
        "labels" => (16, None),
        "clipped" => (32_000, None),
        "wrapped" | "decorated" => (3200, Some(px(600.))),
        case => unreachable!("{case}"),
    };
    let view = window.update(|window, cx| {
        let line = Rc::new(shape(window, len, *case == "decorated", wrap_width));
        window.replace_root(cx, |_, _| TextFrame { line, renders: 0 })
    });
    cx.run_until_idle();
    window.update(|window, _| window.refresh());
    cx.run_until_idle();
    let before = window.update(|_, cx| view.read(cx).renders);
    cx.bench_renderer(view.clone(), |_, window, cx| {
        window.refresh();
        cx.notify();
    });
    window.update(|window, cx| {
        assert!(view.read(cx).renders > before);
        let scene = window.rendered_scene();
        let glyphs = scene.monochrome_sprites.len() + scene.subpixel_sprites.len();
        if *case == "clipped" {
            assert!((100..300).contains(&glyphs), "{glyphs}");
        } else {
            assert_eq!(glyphs, if len == 16 { 6400 } else { len });
        }
        if *case == "decorated" {
            assert!(scene.quads.len() >= 200 && scene.underlines.len() >= 200);
            let blue = gpui::Hsla::from(rgb(0x2244aa));
            let blue_glyphs = scene
                .monochrome_sprites
                .iter()
                .map(|glyph| glyph.color)
                .chain(scene.subpixel_sprites.iter().map(|glyph| glyph.color))
                .filter(|&color| color == blue)
                .count();
            assert_eq!(blue_glyphs, len / 2);
        }
        window.remove_window();
    });
}

#[gpui::bench(inputs = ["label", "paragraph", "wrapped", "rtl", "mixed"], input_name = "selection", group = "LineLayout")]
fn selection(case: &&str, cx: &mut BenchAppContext) {
    let (text, width) = match *case {
        "label" => ("abcd".repeat(4), None),
        "paragraph" => ("abcdefgh".repeat(512), None),
        "wrapped" => ("abcdefgh".repeat(512), Some(px(480.))),
        "rtl" => ("אבגדהוזח".repeat(512), None),
        "mixed" => ("abc אבג 456 xyz مرحبا 123 end".repeat(128), None),
        _ => unreachable!(),
    };
    let range = text.len() / 4..3 * text.len() / 4;
    let runs = [TextRun {
        len: text.len(),
        font: font("Menlo"),
        ..Default::default()
    }];
    let system = cx.read(|app| app.text_system().clone());
    let line = WindowTextSystem::new(system)
        .shape_text(text.into(), px(14.), &runs, width, None)
        .unwrap()
        .remove(0);
    let bounds = line.selection_bounds_for_range(range.clone(), px(18.));
    assert!(bounds.iter().any(|rect| rect.size.width > px(0.)));
    if width.is_some() {
        assert!(bounds.len() > 1);
    } else if *case != "mixed" {
        assert_eq!(bounds.len(), 1);
    }
    cx.bench_iter(|_| {
        black_box(line.selection_bounds_for_range(black_box(range.clone()), px(18.)));
    });
}

#[derive(Clone, Copy)]
enum Query {
    Position,
    Hit,
    Closest,
    Combined,
}

struct Case(Query, usize);

impl fmt::Display for Case {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self.0 {
            Query::Position => "position",
            Query::Hit => "hit",
            Query::Closest => "closest",
            Query::Combined => "combined",
        };
        write!(f, "{name}-{}", self.1)
    }
}

fn cases() -> Vec<Case> {
    [16, 1024, 10240]
        .into_iter()
        .flat_map(|len| {
            [Query::Position, Query::Hit, Query::Closest, Query::Combined]
                .map(|kind| Case(kind, len))
        })
        .collect()
}

#[gpui::bench(inputs = cases(), input_name = "case", group = "LineLayout/query")]
fn query(case: &Case, cx: &mut BenchAppContext) {
    let Case(kind, len) = *case;
    let mut window = cx.add_empty_window();
    let line = window.update(|window, _| shape(window, len, false, (len > 16).then_some(px(600.))));
    let height = px(18.);
    let queries = (0..256)
        .map(|i| {
            // Both revisions agree on caret stops before the final glyph.
            let index = (i * 7937 + 7) % (len - 1);
            let mut position = line.position_for_index(index, height).unwrap();
            position.x += px(1.);
            if line.index_for_position(position, height).is_err() {
                position.x = px(1.);
                position.y += height;
            }
            assert_eq!(line.index_for_position(position, height), Ok(index));
            assert_eq!(line.closest_index_for_position(position, height), Ok(index));
            (index, position)
        })
        .collect::<Vec<_>>();
    cx.bench_iter(|_| {
        for &(index, position) in &queries {
            match kind {
                Query::Position => {
                    black_box(line.position_for_index(index, height));
                }
                Query::Hit => {
                    let _ = black_box(line.index_for_position(position, height));
                }
                Query::Closest => {
                    let _ = black_box(line.closest_index_for_position(position, height));
                }
                Query::Combined => {
                    black_box(line.position_for_index(index, height));
                    let _ = black_box(line.index_for_position(position, height));
                    let _ = black_box(line.closest_index_for_position(position, height));
                }
            }
        }
    });
    window.update(|window, _| window.remove_window());
}

fn styled_fonts(system: &dyn gpui::PlatformTextSystem) -> [gpui::FontId; 2] {
    system
        .add_fonts(vec![
            std::borrow::Cow::Borrowed(include_bytes!(
                "../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf"
            )),
            std::borrow::Cow::Borrowed(include_bytes!(
                "../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Italic.ttf"
            )),
        ])
        .unwrap();
    [
        system.font_id(&font("IBM Plex Sans")).unwrap(),
        system.font_id(&font("IBM Plex Sans").italic()).unwrap(),
    ]
}

#[gpui::bench(inputs = ["tiny", "short", "long", "wide", "narrow"], input_name = "styled_reflow", group = "LineLayout")]
fn styled_reflow(case: &&str, cx: &mut BenchAppContext) {
    let platform = gpui_platform::current_text_system();
    let [regular, italic] = styled_fonts(platform.as_ref());
    assert_ne!(regular, italic);
    let system = Arc::new(gpui::TextSystem::new(platform));
    let span = "some words with different lengths ".repeat(if matches!(*case, "tiny" | "short") {
        1
    } else {
        8
    });
    let count = if *case == "tiny" { 3 } else { 12 };
    let text = SharedString::from(span.repeat(count));
    let runs = (0..count)
        .map(|i| TextRun {
            len: span.len(),
            font: if i % 2 == 0 {
                font("IBM Plex Sans")
            } else {
                font("IBM Plex Sans").italic()
            },
            ..Default::default()
        })
        .collect::<Vec<_>>();
    let width = match *case {
        "wide" => 960.,
        "narrow" => 32.,
        "tiny" => 144.,
        _ => 320.,
    };
    let batch = || {
        let window = WindowTextSystem::new(system.clone());
        let line = window.layout_line(&text, px(12.), &runs, None);
        assert!(line.runs.len() > 1);
        let mut previous = usize::MAX;
        for i in 0..32 {
            let fitted = window
                .shape_text(
                    text.clone(),
                    px(12.),
                    &runs,
                    Some(px(width + i as f32 * 2.)),
                    None,
                )
                .unwrap();
            assert!(Arc::ptr_eq(&line, &fitted[0].unwrapped_layout));
            let breaks = fitted[0].wrap_boundaries().len();
            assert!(breaks > 0 && breaks <= previous);
            previous = breaks;
            black_box(fitted);
        }
    };
    batch();
    cx.bench_iter(|_| batch());
}

#[gpui::bench(inputs = ["single", "short", "decorated", "mixed-scripts", "mixed-fonts"], input_name = "styled_line", group = "LineLayout")]
fn styled_line(case: &&str, cx: &mut BenchAppContext) {
    let system = gpui_platform::current_text_system();
    let [regular, italic] = styled_fonts(system.as_ref());
    let (span, count) = match *case {
        "single" => ("abcdefgh", 1),
        "short" => ("abcdefgh", 8),
        "decorated" => ("abcdefgh", 400),
        "mixed-scripts" => ("café مرحبا 中文 👋 ", 64),
        "mixed-fonts" => ("abcdefgh", 64),
        _ => unreachable!(),
    };
    let text = span.repeat(count);
    let runs = (0..count)
        .map(|i| gpui::FontRun {
            font_id: if *case == "mixed-fonts" && i % 2 == 1 {
                italic
            } else {
                regular
            },
            len: span.len(),
        })
        .collect::<Vec<_>>();
    let layout = || system.layout_line(&text, px(16.), &runs);
    let line = layout();
    assert_eq!(line.len, text.len());
    assert!(line.width > gpui::Pixels::ZERO);
    cx.bench_iter(|_| {
        black_box(layout());
    });
}

#[gpui::bench(inputs = [128usize, 1024, 8192], input_name = "styled_paragraphs", group = "LineLayout")]
fn styled_paragraphs(count: &usize, cx: &mut BenchAppContext) {
    let system = gpui_platform::current_text_system();
    let fonts = styled_fonts(system.as_ref());
    let paragraph = "word\u{2029}";
    let text = paragraph.repeat(*count);
    let runs = (0..*count)
        .map(|i| gpui::FontRun {
            font_id: fonts[i % 2],
            len: paragraph.len(),
        })
        .collect::<Vec<_>>();
    let layout = || system.layout_line(&text, px(16.), &runs);
    let line = layout();
    assert_eq!(line.len, text.len());
    assert!(line.width > gpui::Pixels::ZERO);
    cx.bench_iter(|_| {
        black_box(layout());
    });
}

enum BidiCase {
    Mixed(usize),
    Rtl(usize),
    Ascii(usize),
}

impl fmt::Display for BidiCase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mixed(count) => write!(f, "mixed-{count}"),
            Self::Rtl(count) => write!(f, "rtl-{count}"),
            Self::Ascii(count) => write!(f, "ascii-{count}"),
        }
    }
}

#[gpui::bench(
    inputs = [
        BidiCase::Mixed(64),
        BidiCase::Mixed(512),
        BidiCase::Mixed(2048),
        BidiCase::Mixed(8192),
        BidiCase::Rtl(2048),
        BidiCase::Ascii(2048),
    ],
    input_name = "layout",
    group = "StyledBidi"
)]
fn styled_bidi(case: &BidiCase, cx: &mut BenchAppContext) {
    let (unit, count) = match *case {
        // Дефис внутри RTL-фрагмента заставляет перебрать атрибуты шрифтов.
        BidiCase::Mixed(count) => ("a א-ב ", count),
        BidiCase::Rtl(count) => ("אבגדהו", count),
        BidiCase::Ascii(count) => ("a cat ", count),
    };
    let system = gpui_platform::current_text_system();
    let fonts = styled_fonts(system.as_ref());
    assert_ne!(fonts[0], fonts[1]);
    let text = unit.repeat(count);
    let runs = (0..count)
        .map(|i| gpui::FontRun {
            font_id: fonts[i % 2],
            len: unit.len(),
        })
        .collect::<Vec<_>>();
    let layout = || system.layout_line(&text, px(16.), &runs);

    let line = layout();
    assert_eq!(line.len, text.len());
    assert!(line.width > gpui::Pixels::ZERO);
    let visible_glyphs = line
        .runs
        .iter()
        .flat_map(|run| run.glyphs.iter())
        .filter(|glyph| {
            assert!(glyph.index < text.len() && text.is_char_boundary(glyph.index));
            text.as_bytes()[glyph.index] != b' '
        })
        .count();
    assert_eq!(
        visible_glyphs,
        count * unit.chars().filter(|&ch| ch != ' ').count()
    );

    cx.bench_iter(|_| {
        black_box(layout());
    });
}

// Bypass the window's glyph cache, as when measuring newly visible glyphs.
#[gpui::bench(inputs = ["warm", "changing-size", "with-layout"], input_name = "bounds", group = "LineLayout")]
fn glyph_bounds(case: &&str, cx: &mut BenchAppContext) {
    let system = gpui_platform::current_text_system();
    system
        .add_fonts(vec![std::borrow::Cow::Borrowed(include_bytes!(
            "../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf"
        ))])
        .unwrap();
    let font_id = system.font_id(&font("IBM Plex Sans")).unwrap();
    let text = "The quick brown fox jumps over the lazy dog. ".repeat(4);
    let runs = [gpui::FontRun {
        font_id,
        len: text.len(),
    }];
    let layout = Arc::new(move |system: &dyn gpui::PlatformTextSystem| {
        let line = system.layout_line(&text, px(16.), &runs);
        assert_eq!(line.len, text.len());
        black_box(line);
    });
    layout(system.as_ref());
    let glyphs: Vec<_> = ('!'..='~')
        .map(|ch| system.glyph_for_char(font_id, ch).unwrap())
        .collect();
    let measure = || {
        for i in 0..512 {
            let params = gpui::RenderGlyphParams {
                font_id,
                glyph_id: glyphs[i % glyphs.len()],
                font_size: px(if *case == "changing-size" {
                    16. + i as f32 / 64.
                } else {
                    16.
                }),
                scale_factor: 2.,
                subpixel_variant: Default::default(),
                is_emoji: false,
                subpixel_rendering: false,
                dilation: 0,
            };
            assert!(!black_box(system.glyph_raster_bounds(&params).unwrap()).is_empty());
        }
    };
    if *case == "with-layout" {
        cx.bench_task(|cx| {
            let system = system.clone();
            let layout = layout.clone();
            let task = cx.background_executor().spawn(async move {
                for _ in 0..16 {
                    layout(system.as_ref());
                }
            });
            measure();
            task
        });
    } else {
        cx.bench_iter(|_| measure());
    }
}

#[cfg(target_os = "windows")]
#[gpui::bench(inputs = ["grayscale", "cleartype", "emoji", "interleaved", "pixels-only"], input_name = "raster", group = "LineLayout")]
fn glyph_raster(case: &&str, cx: &mut BenchAppContext) {
    let system = gpui_platform::current_text_system();
    let emoji = *case == "emoji";
    let font_id = system
        .font_id(&font(if emoji { "Segoe UI Emoji" } else { "Segoe UI" }))
        .unwrap();
    let glyphs: Vec<_> = if emoji {
        "😀🙂😂😎😴😺🥰🚀🏆🍎👀👻".chars().collect()
    } else {
        ('!'..='~').collect()
    };
    let entries: Vec<_> = (0..256)
        .map(|i| {
            let params = gpui::RenderGlyphParams {
                font_id,
                glyph_id: system
                    .glyph_for_char(font_id, glyphs[i % glyphs.len()])
                    .unwrap(),
                font_size: px(15. + (i / glyphs.len()) as f32 * 0.25),
                scale_factor: 1.5,
                subpixel_variant: point((i % 4) as u8, 0),
                is_emoji: emoji,
                subpixel_rendering: *case == "cleartype",
                dilation: 0,
            };
            let bounds = system.glyph_raster_bounds(&params).unwrap();
            assert!(!bounds.is_empty());
            let (size, bytes) = system.rasterize_glyph(&params, bounds).unwrap();
            assert_eq!(size, bounds.size);
            assert!(bytes.iter().any(|b| *b != 0));
            (params, bounds)
        })
        .collect();
    cx.bench_iter(|_| {
        for pair in entries.chunks_exact(2) {
            if *case == "interleaved" {
                let first = system.glyph_raster_bounds(&pair[0].0).unwrap();
                let second = system.glyph_raster_bounds(&pair[1].0).unwrap();
                black_box(system.rasterize_glyph(&pair[0].0, first).unwrap());
                black_box(system.rasterize_glyph(&pair[1].0, second).unwrap());
            } else {
                for (params, measured) in pair {
                    let bounds = if *case == "pixels-only" {
                        *measured
                    } else {
                        system.glyph_raster_bounds(params).unwrap()
                    };
                    black_box(system.rasterize_glyph(params, bounds).unwrap());
                }
            }
        }
    });
}

#[gpui::bench(inputs = ["label", "paragraph", "wrapped"], input_name = "visual_caret", group = "LineLayout")]
fn visual_caret(case: &&str, cx: &mut BenchAppContext) {
    use gpui::{VisualCaretDirection, WrapAffinity};

    let (len, width) = match *case {
        "label" => (16, None),
        "paragraph" => (4096, None),
        "wrapped" => (4096, Some(px(480.))),
        _ => unreachable!(),
    };
    let mut window = cx.add_empty_window();
    let line = window.update(|window, _| shape(window, len, false, width));
    let move_left = || {
        line.visual_index_from(
            black_box(len),
            VisualCaretDirection::Left,
            1,
            WrapAffinity::Upstream,
        )
    };
    assert_eq!(move_left(), Some(len - 1));
    cx.bench_iter(|_| {
        black_box(move_left());
    });
    window.update(|window, _| window.remove_window());
}

#[gpui::bench(inputs = ["end", "middle-left", "middle-right", "skip"], input_name = "rtl_caret", group = "LineLayout")]
fn rtl_caret(case: &&str, cx: &mut BenchAppContext) {
    use gpui::{VisualCaretDirection, WrapAffinity};

    let text = "אבגדהוזח".repeat(512);
    let len = text.len();
    let runs = [TextRun {
        len,
        font: font("Menlo"),
        ..Default::default()
    }];
    let system = cx.read(|app| app.text_system().clone());
    let line = WindowTextSystem::new(system)
        .shape_text(text.into(), px(14.), &runs, None, None)
        .unwrap()
        .remove(0);
    let (index, direction, count, expected) = match *case {
        "end" => (len, VisualCaretDirection::Right, 1, len - 2),
        "middle-left" => (len / 2, VisualCaretDirection::Left, 1, len / 2 + 2),
        "middle-right" => (len / 2, VisualCaretDirection::Right, 1, len / 2 - 2),
        "skip" => (len / 2, VisualCaretDirection::Right, 16, len / 2 - 32),
        _ => unreachable!(),
    };
    let step =
        || line.visual_index_from(black_box(index), direction, count, WrapAffinity::Upstream);
    assert_eq!(step(), Some(expected));
    cx.bench_iter(|_| {
        black_box(step());
    });
}

#[gpui::bench(inputs = ["latin", "hebrew", "arabic"], input_name = "wrapped_rows", group = "LineLayout")]
fn wrapped_rows(case: &&str, cx: &mut BenchAppContext) {
    use std::borrow::Cow;

    let system = cx.read(|app| app.text_system().clone());
    system
        .add_fonts(vec![
            Cow::Borrowed(include_bytes!(
                "../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf"
            )),
            Cow::Borrowed(include_bytes!(
                "../../gpui_visual_tests/fonts/noto/NotoSansHebrew-Regular.ttf"
            )),
            Cow::Borrowed(include_bytes!(
                "../../gpui_visual_tests/fonts/noto/NotoSansArabic-Regular.ttf"
            )),
        ])
        .unwrap();
    let font = gpui::Font {
        fallbacks: Some(gpui::FontFallbacks::from_fonts(vec![
            "Noto Sans Hebrew".into(),
            "Noto Sans Arabic".into(),
        ])),
        ..font("IBM Plex Sans")
    };
    let window = WindowTextSystem::new(system);
    let lines = (0..128)
        .map(|i| {
            let text = match *case {
                "latin" => format!("The price is {i} until the end of the month"),
                "hebrew" => format!("מחיר המוצר הוא {i} שקלים בלבד עד סוף החודש"),
                "arabic" => format!("سعر المنتج هو {i} حتى نهاية هذا الشهر"),
                _ => unreachable!(),
            };
            let run = TextRun {
                len: text.len(),
                font: font.clone(),
                ..Default::default()
            };
            (SharedString::from(text), [run])
        })
        .collect::<Vec<_>>();
    let shape = |(text, runs): &(SharedString, [TextRun; 1])| {
        window
            .shape_text(text.clone(), px(16.), runs, Some(px(120.)), None)
            .unwrap()
    };
    for line in &lines {
        assert!(shape(line)[0].row_count() > 1);
    }
    let paragraph = "The quick brown fox jumps over the lazy dog. ".repeat(6);
    for i in 0..1024 {
        let text = format!("{i} {paragraph}");
        let runs = [TextRun {
            len: text.len(),
            font: gpui::font("IBM Plex Sans"),
            ..Default::default()
        }];
        window.layout_line(text.as_str(), px(16.), &runs, None);
    }
    cx.bench_iter(|_| {
        for line in &lines {
            black_box(shape(line));
        }
    });
}

struct WrappedMixedCaretCase {
    width: u32,
    direction: VisualCaretDirection,
    full_line: bool,
}

impl fmt::Display for WrappedMixedCaretCase {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let direction = match self.direction {
            VisualCaretDirection::Left => "left",
            VisualCaretDirection::Right => "right",
        };
        let distance = if self.full_line { "full" } else { "single" };
        write!(formatter, "{}-{distance}-{direction}", self.width)
    }
}

fn wrapped_mixed_caret_cases() -> impl Iterator<Item = WrappedMixedCaretCase> {
    [480, 1920].into_iter().flat_map(|width| {
        [VisualCaretDirection::Left, VisualCaretDirection::Right]
            .into_iter()
            .flat_map(move |direction| {
                [false, true].map(|full_line| WrappedMixedCaretCase {
                    width,
                    direction,
                    full_line,
                })
            })
    })
}

#[gpui::bench(inputs = wrapped_mixed_caret_cases(), input_name = "wrapped_mixed_caret", group = "LineLayout")]
fn wrapped_mixed_caret(case: &WrappedMixedCaretCase, cx: &mut BenchAppContext) {
    let text = format!(
        "Start here {} done now",
        "office notes שלום עולם and status ".repeat(64),
    );
    let len = text.len();
    let runs = [TextRun {
        len,
        font: font("Menlo"),
        ..Default::default()
    }];
    let system = cx.read(|app| app.text_system().clone());
    let mut lines = WindowTextSystem::new(system)
        .shape_text(
            text.into(),
            px(14.),
            &runs,
            Some(px(case.width as f32)),
            None,
        )
        .expect("сформировать смешанную строку");
    assert_eq!(lines.len(), 1);
    let line = lines.remove(0);
    assert_eq!(line.len(), len);
    assert!(line.row_count() > 1);

    let mut clusters: Vec<_> = line
        .rows()
        .flat_map(|row| row.runs().flat_map(|(_, glyphs)| glyphs))
        .map(|glyph| glyph.index)
        .collect();
    assert!(clusters.windows(2).any(|pair| pair[0] < pair[1]));
    assert!(clusters.windows(2).any(|pair| pair[0] > pair[1]));
    clusters.sort_unstable();
    clusters.dedup();
    assert_eq!(clusters[0], 0);
    assert!(clusters[clusters.len() - 1] < len);

    let (start, target, adjacent) = match case.direction {
        VisualCaretDirection::Left => (len, 0, clusters[clusters.len() - 1]),
        VisualCaretDirection::Right => (0, len, clusters[1]),
    };
    let (count, expected) = if case.full_line {
        (clusters.len(), target)
    } else {
        (1, adjacent)
    };
    let step = |count| {
        line.visual_index_from(
            black_box(start),
            case.direction,
            count,
            WrapAffinity::Upstream,
        )
    };
    assert_eq!(step(count), Some(expected), "{case}");
    if case.full_line {
        assert_eq!(step(count + 1), None, "{case}");
    }
    cx.bench_iter(|_| {
        black_box(step(black_box(count)));
    });
}

gpui::bench_group!(
    benches,
    cache_hits,
    hard_lines,
    replay_labels,
    redraw_labels,
    reflow,
    reflow_bidi,
    mixed_scripts,
    wrapped_rows,
    paint,
    selection,
    query,
    visual_caret,
    rtl_caret,
    wrapped_mixed_caret,
    styled_reflow,
    styled_line,
    styled_paragraphs,
    styled_bidi,
    glyph_bounds
);
#[cfg(target_os = "windows")]
gpui::bench_group!(direct_write, glyph_raster);
#[cfg(target_os = "windows")]
gpui::bench_main!(benches, direct_write);
#[cfg(not(target_os = "windows"))]
gpui::bench_main!(benches);
