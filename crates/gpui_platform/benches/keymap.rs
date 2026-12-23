use std::{hint::black_box, time::Duration};

use bench_metrics::MetricReport;
use criterion::{BenchmarkId, Criterion};
use gpui::{Action, BenchMeasurement, KeyBinding, KeyContext, Keymap, Keystroke};

gpui::actions!(keymap_bench, [OpenFile, SelectSymbol, SendCharacter, Other]);

const SHORTCUTS: [&str; 32] = [
    "ctrl-p",
    "alt-s",
    "ß",
    "ctrl-a",
    "ctrl-c",
    "ctrl-v",
    "ctrl-x",
    "ctrl-z",
    "ctrl-shift-z",
    "ctrl-f",
    "ctrl-h",
    "ctrl-s",
    "ctrl-shift-s",
    "ctrl-n",
    "ctrl-w",
    "ctrl-tab",
    "ctrl-shift-tab",
    "ctrl-space",
    "ctrl-enter",
    "alt-enter",
    "alt-left",
    "alt-right",
    "shift-tab",
    "escape",
    "home",
    "end",
    "pageup",
    "pagedown",
    "f2",
    "f5",
    "f12",
    "delete",
];

const VIEWS: [&str; 16] = [
    "Editor",
    "Terminal",
    "Workspace",
    "Pane",
    "ProjectPanel",
    "Search",
    "Outline",
    "Debugger",
    "Diff",
    "GitPanel",
    "FilePicker",
    "CommandPalette",
    "Settings",
    "MarkdownPreview",
    "Problems",
    "Notifications",
];

const MODES: [&str; 4] = ["browse", "search", "select", "rename"];

fn keymap_with_bindings(count: usize) -> Keymap {
    let mut bindings = vec![
        KeyBinding::new("ctrl-p", OpenFile, Some("Editor")),
        KeyBinding::new("alt-s", SelectSymbol, Some("Editor")),
        KeyBinding::new("ß", SendCharacter, Some("Terminal")),
    ];
    for index in 0..count - bindings.len() {
        let shortcut = index % SHORTCUTS.len();
        let context = (shortcut + index / SHORTCUTS.len()) % (VIEWS.len() * MODES.len());
        let view = VIEWS[context % VIEWS.len()];
        let mode = MODES[context / VIEWS.len()];
        let predicate = format!("{view} && mode == {mode}");
        bindings.push(KeyBinding::new(
            SHORTCUTS[shortcut],
            Other,
            Some(&predicate),
        ));
    }
    Keymap::new(bindings)
}

fn keymap_input(criterion: &mut Criterion<BenchMeasurement>) {
    let editor = ["Workspace", "Pane", "Editor"].map(|context| KeyContext::parse(context).unwrap());
    let terminal =
        ["Workspace", "Pane", "Terminal"].map(|context| KeyContext::parse(context).unwrap());
    let cases: [(&str, &str, &[KeyContext], &dyn Action); 3] = [
        ("ctrl", "ctrl-p", &editor, &OpenFile),
        ("alt_physical", "alt-s->ß", &editor, &SelectSymbol),
        ("alt_character", "alt-s->ß", &terminal, &SendCharacter),
    ];

    let mut group = criterion.benchmark_group("KeymapInput");
    for count in [16, 256, 2048] {
        let keymap = keymap_with_bindings(count);
        assert_eq!(keymap.bindings().len(), count);
        for (case, input, context, expected) in cases {
            let input = [Keystroke::parse(input).unwrap()];
            let (matches, pending) = keymap.bindings_for_input(&input, context);
            assert!(!pending, "{case}/{count}");
            assert_eq!(matches.len(), 1, "{case}/{count}");
            assert!(matches[0].action().partial_eq(expected), "{case}/{count}");

            let report = MetricReport::new();
            group.bench_function(BenchmarkId::new(case, count), |bencher| {
                report.iter(bencher, || {
                    black_box(keymap.bindings_for_input(black_box(&input), black_box(context)))
                });
            });
            report.print("  ");
        }
    }
    group.finish();
}

fn chord_hints(criterion: &mut Criterion<BenchMeasurement>) {
    const CHORDS: [&str; 16] = [
        "ctrl-k a", "ctrl-k b", "ctrl-k c", "ctrl-k d", "ctrl-k e", "ctrl-k f", "ctrl-k g",
        "ctrl-k h", "ctrl-k i", "ctrl-k j", "ctrl-k k", "ctrl-k l", "ctrl-k m", "ctrl-k n",
        "ctrl-k o", "ctrl-k p",
    ];
    let context = ["Workspace", "Pane", "Editor mode = browse"]
        .map(|context| KeyContext::parse(context).unwrap());
    let prefix = [Keystroke::parse("ctrl-k").unwrap()];
    let mut group = criterion.benchmark_group("KeymapChordHints");
    for count in [1, 16, 256, 1024] {
        let mut bindings = Vec::new();
        for index in 0..count {
            let scope = index / CHORDS.len();
            let view = VIEWS[scope % VIEWS.len()];
            let mode = MODES[scope / VIEWS.len() % MODES.len()];
            let predicate = format!("{view} && mode == {mode}");
            bindings.push(KeyBinding::new(
                CHORDS[index % CHORDS.len()],
                Other,
                Some(&predicate),
            ));
        }
        for (case, disabled) in [("plain", false), ("disabled", true)] {
            let mut keymap = Keymap::new(bindings.clone());
            if disabled {
                keymap.add_bindings([KeyBinding::new(CHORDS[0], gpui::NoAction, Some("Editor"))]);
            }
            let hints = keymap.possible_next_bindings_for_input(&prefix, &context);
            let expected = bindings
                .iter()
                .take(count.min(CHORDS.len()))
                .skip(usize::from(disabled))
                .rev();
            assert!(
                hints
                    .iter()
                    .map(KeyBinding::keystrokes)
                    .eq(expected.map(KeyBinding::keystrokes))
            );
            let report = MetricReport::new();
            group.bench_function(BenchmarkId::new(case, count), |bencher| {
                report.iter(bencher, || {
                    black_box(
                        keymap.possible_next_bindings_for_input(
                            black_box(&prefix),
                            black_box(&context),
                        ),
                    )
                });
            });
            report.print("  ");
        }
    }
    group.finish();
}

fn menu_shortcut(criterion: &mut Criterion<BenchMeasurement>) {
    let editor = ["Workspace", "Pane", "Editor"].map(|context| KeyContext::parse(context).unwrap());
    let mut group = criterion.benchmark_group("KeymapMenuShortcut");
    for count in [0, 16, 128, 512] {
        let mut keymap = keymap_with_bindings(256);
        keymap.add_bindings((0..count).map(|index| {
            let view = VIEWS[index / SHORTCUTS.len()];
            let predicate = format!("{view} && mode == browse");
            KeyBinding::new(
                SHORTCUTS[index % SHORTCUTS.len()],
                gpui::NoAction,
                Some(&predicate),
            )
        }));
        let lookup = || {
            keymap
                .bindings_for_action_in_context(black_box(&SelectSymbol), black_box(&editor))
                .next_back()
        };
        let expected = keymap.bindings().nth(1).unwrap();
        assert!(lookup().is_some_and(|binding| std::ptr::eq(binding, expected)));
        let report = MetricReport::new();
        group.bench_function(BenchmarkId::from_parameter(count), |bencher| {
            report.iter(bencher, || black_box(lookup()));
        });
        report.print("  ");
    }

    let mut disabled = Keymap::new(
        VIEWS
            .map(|view| KeyBinding::new("ctrl-k p", SelectSymbol, Some(view)))
            .into(),
    );
    disabled.add_bindings([KeyBinding::new("ctrl-k p", gpui::NoAction, None)]);
    let lookup = || {
        disabled
            .bindings_for_action_in_context(black_box(&SelectSymbol), black_box(&editor))
            .next_back()
    };
    assert!(lookup().is_none());
    let report = MetricReport::new();
    group.bench_function("disabled-chord", |bencher| {
        report.iter(bencher, || black_box(lookup()));
    });
    report.print("  ");
    group.finish();
}

gpui::bench_group! {
    name = benches;
    config = Criterion::default()
        .sample_size(20)
        .warm_up_time(Duration::from_millis(500))
        .measurement_time(Duration::from_secs(2))
        .without_plots();
    targets = keymap_input, chord_hints, menu_shortcut
}
gpui::bench_main!(benches);
