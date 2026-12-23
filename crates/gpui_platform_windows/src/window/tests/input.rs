use super::{
    super::WindowsDragDropHandler, drop_files_global, inspect_window_on, with_custom_title_bar,
};
use crate::{WindowsPlatform, window::WindowsWindowInner};
use futures::{FutureExt, StreamExt, channel::mpsc};
use gpui::{
    App, Bounds, DispatchEventResult, FileDragPaths, FileDropEvent, InputHandler, MouseButton,
    Pixels, PlatformInput, PlatformInputHandler, Point, ScrollDelta, ScrollSource, UTF16Selection,
    Window, WindowBounds, point, px,
};
use std::{cell::RefCell, mem::ManuallyDrop, ops::Range, path::PathBuf, rc::Rc};
use windows::{
    Win32::{
        Foundation::{HGLOBAL, LPARAM, POINT, POINTL, WPARAM},
        Graphics::Gdi::ClientToScreen,
        System::{
            Com::{
                DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
            },
            Memory::{GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc},
            Ole::{
                CF_HDROP, CF_UNICODETEXT, CLIPBOARD_FORMAT, DROPEFFECT, DROPEFFECT_COPY,
                DROPEFFECT_NONE, IDropTarget,
            },
            SystemServices::{MK_CONTROL, MK_LBUTTON, MK_RBUTTON, MK_SHIFT, MK_XBUTTON1},
        },
        UI::{
            Input::KeyboardAndMouse::{GetCapture, VK_F8},
            Shell::SHCreateDataObject,
            WindowsAndMessaging::*,
        },
    },
    core::Owned,
};

#[test]
fn function_key_messages_reach_the_window_in_order() -> anyhow::Result<()> {
    let platform = Rc::new(WindowsPlatform::for_window_tests()?);
    let (down, up) = inspect_window_on(
        platform.clone(),
        WindowBounds::Windowed,
        None,
        async move |_, hwnd, _| {
            let (send, mut received) = mpsc::unbounded();
            let inner = platform.window_for_test(hwnd).unwrap();
            inner.state.callbacks.input.set(Some(Box::new(move |event| {
                if matches!(event, PlatformInput::KeyDown(_) | PlatformInput::KeyUp(_)) {
                    let _ = send.unbounded_send(event);
                }
                DispatchEventResult {
                    propagate: false,
                    default_prevented: false,
                }
            })));
            // Key down goes through the message loop's accelerator translation.
            let key = WPARAM(VK_F8.0.into());
            let down = 1 | (0x42 << 16);
            // SAFETY: Both messages target a live test HWND and carry only values.
            unsafe {
                PostMessageW(Some(hwnd), WM_KEYDOWN, key, LPARAM(down)).unwrap();
                PostMessageW(Some(hwnd), WM_KEYUP, key, LPARAM(down | (3 << 30))).unwrap();
            }
            (received.next().await, received.next().await)
        },
    )?;
    assert!(
        matches!(down, Some(PlatformInput::KeyDown(event)) if event.keystroke.key == "f8" && !event.is_held)
    );
    assert!(matches!(up, Some(PlatformInput::KeyUp(event)) if event.keystroke.key == "f8"));
    Ok(())
}

#[test]
fn handled_side_button_messages_return_true() -> anyhow::Result<()> {
    use gpui::NavigationDirection::{Back, Forward};
    use windows::Win32::System::SystemServices::MK_XBUTTON2;

    let (events, results) = with_custom_title_bar(|_, hwnd, _, platform| {
        let inner = platform.window_for_test(hwnd).unwrap();
        let events = Rc::new(RefCell::new(Vec::new()));
        inner.state.callbacks.input.set(Some(Box::new({
            let events = events.clone();
            move |event| {
                match event {
                    PlatformInput::MouseDown(e) => events.borrow_mut().push((e.button, true)),
                    PlatformInput::MouseUp(e) => events.borrow_mut().push((e.button, false)),
                    _ => {}
                }
                DispatchEventResult {
                    propagate: false,
                    default_prevented: true,
                }
            }
        })));
        let mut results = Vec::new();
        for (button, flag) in [(XBUTTON1, MK_XBUTTON1), (XBUTTON2, MK_XBUTTON2)] {
            let id = (button as usize) << 16;
            for (msg, flags) in [(WM_XBUTTONDOWN, flag.0 as usize), (WM_XBUTTONUP, 0)] {
                // SAFETY: Only scalar mouse messages go to this test's own HWND.
                let result = unsafe { SendMessageW(hwnd, msg, Some(WPARAM(id | flags)), None) };
                results.push(result.0);
            }
        }
        (events.take(), results)
    })?;
    assert_eq!(
        events,
        [
            (MouseButton::Navigate(Back), true),
            (MouseButton::Navigate(Back), false),
            (MouseButton::Navigate(Forward), true),
            (MouseButton::Navigate(Forward), false),
        ]
    );
    assert_eq!(results, [1, 1, 1, 1]);
    Ok(())
}

#[test]
fn capture_lasts_until_the_last_button_is_released() -> anyhow::Result<()> {
    let back = (XBUTTON1 as usize) << 16;
    let (left, right, x1) = (
        MK_LBUTTON.0 as usize,
        MK_RBUTTON.0 as usize,
        MK_XBUTTON1.0 as usize,
    );
    // Each step is a message, its `wParam`, and whether the window owns the capture afterwards.
    // The flags in `wParam` name the buttons that are down after the message.
    let sequences = [
        vec![
            (WM_LBUTTONDOWN, left, true),
            (WM_RBUTTONDOWN, left | right, true),
            (WM_RBUTTONUP, left, true),
            (WM_LBUTTONUP, 0, false),
        ],
        vec![
            (WM_LBUTTONDOWN, left, true),
            (WM_RBUTTONDOWN, left | right, true),
            (WM_LBUTTONUP, right, true),
            (WM_RBUTTONUP, 0, false),
        ],
        vec![
            (WM_LBUTTONDOWN, left, true),
            (WM_XBUTTONDOWN, back | left | x1, true),
            (WM_XBUTTONUP, back | left, true),
            (WM_LBUTTONUP, 0, false),
        ],
        // Shift and control are reported in the same flags, but they aren't buttons.
        vec![
            (WM_LBUTTONDOWN, left, true),
            (WM_LBUTTONUP, (MK_SHIFT | MK_CONTROL).0 as usize, false),
        ],
    ];
    for steps in sequences {
        let (expected, captured): (Vec<_>, Vec<_>) =
            with_custom_title_bar(move |_, hwnd, _, _| {
                steps
                    .into_iter()
                    .map(|(message, flags, expected)| {
                        let position = LPARAM(64 | (80 << 16));
                        // SAFETY: The HWND belongs to this UI thread. The messages contain only
                        // packed integer coordinates and button flags.
                        let captured = unsafe {
                            SendMessageW(hwnd, message, Some(WPARAM(flags)), Some(position));
                            GetCapture() == hwnd
                        };
                        ((message, expected), (message, captured))
                    })
                    .unzip()
            })?;
        assert_eq!(captured, expected);
    }
    Ok(())
}

#[test]
fn returning_to_the_same_position_delivers_one_mouse_move() -> anyhow::Result<()> {
    use windows::Win32::UI::Controls::WM_MOUSELEAVE;

    let moves = with_custom_title_bar(|_, hwnd, _, platform| {
        let inner = platform.window_for_test(hwnd).unwrap();
        let moves = Rc::new(RefCell::new(Vec::new()));
        inner.state.callbacks.input.set(Some(Box::new({
            let moves = moves.clone();
            move |event| {
                match event {
                    PlatformInput::MouseMove(e) => moves.borrow_mut().push(Some(e.position)),
                    PlatformInput::MouseExited(_) => moves.borrow_mut().push(None),
                    _ => {}
                }
                DispatchEventResult::default()
            }
        })));
        let position = LPARAM(16 | (32 << 16));
        // SAFETY: The test owns this hidden window. No message carries pointers.
        unsafe {
            SendMessageW(hwnd, WM_MOUSEMOVE, None, Some(position));
            SendMessageW(hwnd, WM_MOUSEMOVE, None, Some(position));
            SendMessageW(hwnd, WM_MOUSELEAVE, None, None);
            SendMessageW(hwnd, WM_MOUSEMOVE, None, Some(position));
            SendMessageW(hwnd, WM_MOUSEMOVE, None, Some(position));
        }
        moves.take()
    })?;
    assert!(
        matches!(moves.as_slice(), [Some(first), None, Some(last)] if first == last),
        "{moves:?}"
    );
    Ok(())
}

#[test]
fn title_bar_tab_drag_holds_the_capture_until_release() -> anyhow::Result<()> {
    use gpui::{
        AppContext, Context, Empty, InteractiveElement, IntoElement, ParentElement, Render,
        StatefulInteractiveElement, Styled, WindowControlArea, div,
    };

    struct TitleBar;
    impl Render for TitleBar {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .window_control_area(WindowControlArea::Drag)
                .child(
                    div()
                        .id("tab")
                        .size_full()
                        // Without this, Windows moves the window instead.
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_drag((), |_, _, _, cx| cx.new(|_| Empty)),
                )
        }
    }

    let platform = Rc::new(WindowsPlatform::for_window_tests()?);
    let (captured, dragging, released, dropped) = inspect_window_on(
        platform,
        WindowBounds::Windowed,
        None,
        async move |cx, hwnd, _| {
            cx.update(|window, cx| {
                window.replace_root(cx, |_, _| TitleBar);
                window.draw(cx).clear(cx);
            })
            .unwrap();
            let mut press = POINT { x: 32, y: 32 };
            // SAFETY: The test HWND is live and press is writable.
            unsafe { ClientToScreen(hwnd, &mut press).ok().unwrap() };
            let press = LPARAM((press.x as u16 as u32 | (press.y as u32) << 16) as isize);
            let outside = LPARAM(-32i16 as u16 as isize | (32 << 16));
            let held = WPARAM(MK_LBUTTON.0 as usize);

            // SAFETY: The HWND belongs to this UI thread and the messages carry only integers.
            let captured = unsafe {
                let caption = Some(WPARAM(HTCAPTION as usize));
                SendMessageW(hwnd, WM_NCLBUTTONDOWN, caption, Some(press));
                GetCapture() == hwnd
            };
            // With the capture, Windows reports the pointer outside the window as client messages.
            // SAFETY: As above.
            unsafe { SendMessageW(hwnd, WM_MOUSEMOVE, Some(held), Some(outside)) };
            let dragging = cx.update(|_, cx| cx.has_active_drag()).unwrap();
            // SAFETY: As above.
            let released = unsafe {
                SendMessageW(hwnd, WM_LBUTTONUP, None, Some(outside));
                GetCapture().is_invalid()
            };
            let dropped = !cx.update(|_, cx| cx.has_active_drag()).unwrap();
            (captured, dragging, released, dropped)
        },
    )?;
    assert!(
        captured,
        "a drag from the title bar stops at the window edge"
    );
    assert!(dragging && released && dropped);
    Ok(())
}

#[test]
fn caption_drag_starts_while_the_left_button_is_held() -> anyhow::Result<()> {
    use gpui::{
        AppContext, Context, Empty, InteractiveElement, IntoElement, Render,
        StatefulInteractiveElement, Styled, WindowControlArea, div,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyboardState, SetKeyboardState, VK_LBUTTON,
    };

    struct Tab;
    impl Render for Tab {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .id("tab")
                .size_full()
                .window_control_area(WindowControlArea::Drag)
                .on_drag((), |_, _, _, cx| cx.new(|_| Empty))
        }
    }

    let platform = Rc::new(WindowsPlatform::for_window_tests()?);
    let dragging = inspect_window_on(
        platform.clone(),
        WindowBounds::Windowed,
        None,
        async move |cx, hwnd, _| {
            cx.update(|window, cx| {
                window.replace_root(cx, |_, _| Tab);
                window.draw(cx).clear(cx);
            })
            .unwrap();
            // Deliver the press to GPUI without entering the native window move loop.
            let inner = platform.window_for_test(hwnd).unwrap();
            let mut dispatch = inner.state.callbacks.input.take().unwrap();
            inner.state.callbacks.input.set(Some(Box::new(move |event| {
                let mut result = dispatch(event);
                result.propagate = false;
                result
            })));

            let caption = Some(WPARAM(HTCAPTION as usize));
            let screen = |x| {
                let mut point = POINT { x, y: 32 };
                // SAFETY: The test HWND is live and point is writable.
                unsafe { ClientToScreen(hwnd, &mut point).ok().unwrap() };
                LPARAM((point.x as u16 as u32 | (point.y as u32) << 16) as isize)
            };
            let (down, moved) = (screen(32), screen(96));
            // SendMessageW does not update the thread's keyboard state.
            // SAFETY: Both arrays have 256 entries. Only this thread's input state
            // changes and both messages target its own live HWND.
            unsafe {
                let mut saved = [0; 256];
                GetKeyboardState(&mut saved).unwrap();
                let mut held = saved;
                held[VK_LBUTTON.0 as usize] |= 0x80;
                SetKeyboardState(&held).unwrap();
                SendMessageW(hwnd, WM_NCLBUTTONDOWN, caption, Some(down));
                SendMessageW(hwnd, WM_NCMOUSEMOVE, caption, Some(moved));
                SetKeyboardState(&saved).unwrap();
            }
            cx.update(|_, cx| cx.has_active_drag()).unwrap()
        },
    )?;
    assert!(dragging);
    Ok(())
}

#[test]
fn title_bar_reports_the_back_and_forward_buttons() -> anyhow::Result<()> {
    use gpui::NavigationDirection::{Back, Forward};

    let events = with_custom_title_bar(|_, hwnd, _, platform| {
        let inner = platform.window_for_test(hwnd).unwrap();
        let events = Rc::new(RefCell::new(Vec::new()));
        inner.state.callbacks.input.set(Some(Box::new({
            let events = events.clone();
            move |event| {
                events.borrow_mut().extend(match event {
                    PlatformInput::MouseDown(event) => Some(("down", event.button)),
                    PlatformInput::MouseUp(event) => Some(("up", event.button)),
                    _ => None,
                });
                DispatchEventResult {
                    propagate: false,
                    default_prevented: false,
                }
            }
        })));
        for (message, button) in [
            (WM_NCXBUTTONDOWN, XBUTTON1),
            (WM_NCXBUTTONUP, XBUTTON1),
            (WM_NCXBUTTONDBLCLK, XBUTTON1),
            (WM_NCXBUTTONUP, XBUTTON1),
            (WM_NCXBUTTONDOWN, XBUTTON2),
            (WM_NCXBUTTONUP, XBUTTON2),
        ] {
            let flags = WPARAM(HTCAPTION as usize | (button as usize) << 16);
            // SAFETY: The messages target the live test window and carry only integers.
            unsafe { SendMessageW(hwnd, message, Some(flags), Some(LPARAM(0x0010_0010))) };
        }
        events.take()
    })?;
    let [back, forward] = [Back, Forward].map(MouseButton::Navigate);
    assert_eq!(
        events,
        [
            ("down", back),
            ("up", back),
            ("down", back),
            ("up", back),
            ("down", forward),
            ("up", forward),
        ]
    );
    Ok(())
}

#[test]
fn client_drag_captures_until_release_and_wheels_use_screen_coordinates() -> anyhow::Result<()> {
    let (captured, released, events, scale) =
        with_custom_title_bar(|window, hwnd, _, platform| {
            let inner = platform.window_for_test(hwnd).unwrap();
            let settings = &inner.system_settings().mouse_wheel_settings;
            settings.wheel_scroll_lines.set(3);
            settings.wheel_scroll_chars.set(3);
            let events = Rc::new(RefCell::new(Vec::new()));
            inner.state.callbacks.input.set(Some(Box::new({
                let events = events.clone();
                move |event| {
                    events.borrow_mut().push(event);
                    DispatchEventResult {
                        propagate: false,
                        default_prevented: false,
                    }
                }
            })));
            let coords = |x: i32, y: i32| LPARAM(((x & 0xffff) | (y << 16)) as isize);
            let mut screen = POINT { x: 64, y: 80 };
            // SAFETY: The HWND belongs to this UI thread. The messages contain only
            // packed integer coordinates, button flags and signed wheel deltas.
            unsafe {
                SendMessageW(hwnd, WM_LBUTTONDOWN, Some(WPARAM(1)), Some(coords(64, 80)));
                SendMessageW(hwnd, WM_MOUSEMOVE, Some(WPARAM(1)), Some(coords(160, 120)));
                let captured = GetCapture() == hwnd;
                SendMessageW(hwnd, WM_LBUTTONUP, None, Some(coords(160, 120)));
                let released = GetCapture().is_invalid();
                ClientToScreen(hwnd, &mut screen).ok().unwrap();
                for message in [WM_MOUSEWHEEL, WM_MOUSEHWHEEL] {
                    for delta in [120i16, -120] {
                        SendMessageW(
                            hwnd,
                            message,
                            Some(WPARAM((delta as u16 as usize) << 16)),
                            Some(coords(screen.x, screen.y)),
                        );
                    }
                }
                (captured, released, events, window.scale_factor())
            }
        })?;
    assert!(captured && released);
    let mut events = events.take().into_iter();
    let start = point(px(64. / scale), px(80. / scale));
    let end = point(px(160. / scale), px(120. / scale));
    assert!(
        matches!(events.next(), Some(PlatformInput::MouseDown(e)) if e.button == MouseButton::Left && e.position == start)
    );
    assert!(
        matches!(events.next(), Some(PlatformInput::MouseMove(e)) if e.pressed_button == Some(MouseButton::Left) && e.position == end)
    );
    assert!(
        matches!(events.next(), Some(PlatformInput::MouseUp(e)) if e.button == MouseButton::Left && e.position == end)
    );
    for (horizontal, sign) in [(false, 1.), (false, -1.), (true, -1.), (true, 1.)] {
        let Some(PlatformInput::Scroll(event)) = events.next() else {
            panic!("missing wheel event")
        };
        assert_eq!(event.position, start);
        assert_eq!(event.source, ScrollSource::Pointer);
        let ScrollDelta::Lines(delta) = event.delta else {
            panic!("expected discrete wheel")
        };
        let (axis, other) = if horizontal || event.modifiers.shift {
            (delta.x, delta.y)
        } else {
            (delta.y, delta.x)
        };
        assert_eq!(other, 0.);
        assert_eq!(axis.signum(), sign);
    }
    Ok(())
}

#[test]
fn page_scroll_uses_the_logical_window_height() -> anyhow::Result<()> {
    let (events, height) = with_custom_title_bar(|window, hwnd, _, platform| {
        let inner = platform.window_for_test(hwnd).unwrap();
        let settings = &inner.system_settings().mouse_wheel_settings;
        settings.wheel_scroll_chars.set(5);
        let events = Rc::new(RefCell::new(Vec::new()));
        inner.state.callbacks.input.set(Some(Box::new({
            let events = events.clone();
            move |event| {
                if let PlatformInput::Scroll(event) = event {
                    events.borrow_mut().push((
                        event.delta,
                        event.modifiers.shift,
                        event.modifiers.control,
                    ));
                }
                DispatchEventResult {
                    propagate: false,
                    default_prevented: false,
                }
            }
        })));
        for (message, setting, delta, flags) in [
            (WM_MOUSEWHEEL, u32::MAX, 120i16, 0),
            (WM_MOUSEWHEEL, u32::MAX, -60, 0),
            (WM_MOUSEWHEEL, 3, 60, MK_CONTROL.0),
            (WM_MOUSEWHEEL, 0, 120, 0),
            (WM_MOUSEWHEEL, u32::MAX, 60, MK_SHIFT.0),
            (WM_MOUSEHWHEEL, 3, 120, (MK_CONTROL | MK_SHIFT).0),
            (WM_MOUSEHWHEEL, 3, -60, 0),
        ] {
            settings.wheel_scroll_lines.set(setting);
            let wheel = WPARAM(((delta as u16 as usize) << 16) | flags as usize);
            // SAFETY: Only the hidden test window receives the packed wheel delta.
            unsafe { SendMessageW(hwnd, message, Some(wheel), Some(LPARAM(0))) };
        }
        (events.take(), window.viewport_size().height)
    })?;
    assert!(height > px(0.));
    let [
        (ScrollDelta::Pixels(up), false, false),
        (ScrollDelta::Pixels(down), false, false),
        (ScrollDelta::Lines(lines), false, true),
        (ScrollDelta::Lines(disabled), false, false),
        (ScrollDelta::Lines(shifted), true, false),
        (ScrollDelta::Lines(horizontal), true, true),
        (ScrollDelta::Lines(reverse), false, false),
    ] = events.as_slice()
    else {
        panic!("unexpected wheel events: {events:?}")
    };
    assert_eq!(*up, point(px(0.), height));
    assert_eq!(*down, point(px(0.), height * -0.5));
    assert_eq!(*lines, point(0., 1.5));
    assert_eq!(*disabled, point(0., 0.));
    assert_eq!(*shifted, point(2.5, 0.));
    assert_eq!(*horizontal, point(-5., 0.));
    assert_eq!(*reverse, point(2.5, 0.));
    Ok(())
}

#[test]
fn character_messages_honor_the_repeat_count() -> anyhow::Result<()> {
    let platform = Rc::new(WindowsPlatform::for_window_tests()?);
    let text = inspect_window_on(
        platform.clone(),
        WindowBounds::Windowed,
        None,
        async move |cx, hwnd, _| {
            let inner = platform.window_for_test(hwnd).unwrap();
            let (send, mut commits) = mpsc::unbounded();
            inner
                .state
                .input_handler
                .set(Some(PlatformInputHandler::new(
                    cx.clone(),
                    Box::new(Commit(send)),
                )));
            for (ch, count) in [('a', 1), ('ж', 3), ('😀', 2), ('b', 0)] {
                for &unit in ch.encode_utf16(&mut [0; 2]).iter() {
                    // SAFETY: The test owns this window. WM_CHAR carries a UTF-16 unit and flags.
                    unsafe {
                        SendMessageW(
                            hwnd,
                            WM_CHAR,
                            Some(WPARAM(unit as usize)),
                            Some(LPARAM((0x1e << 16) | count)),
                        );
                    }
                }
            }
            let mut text = String::new();
            while let Ok(commit) = commits.try_recv() {
                text.push_str(&commit);
            }
            text
        },
    )?;
    assert_eq!(text, "aжжж😀😀b");
    Ok(())
}

#[test]
fn ime_character_commits_to_the_window_input_handler() -> anyhow::Result<()> {
    let platform = Rc::new(WindowsPlatform::for_window_tests()?);
    let text = inspect_window_on(
        platform.clone(),
        WindowBounds::Windowed,
        None,
        async move |cx, hwnd, _| {
            let inner = platform.window_for_test(hwnd).unwrap();
            let (send, mut commits) = mpsc::unbounded();
            inner
                .state
                .input_handler
                .set(Some(PlatformInputHandler::new(
                    cx.clone(),
                    Box::new(Commit(send)),
                )));
            // SAFETY: DefWindowProcW turns this UTF-16 unit into WM_CHAR on the live Unicode HWND.
            unsafe {
                SendMessageW(
                    hwnd,
                    WM_IME_CHAR,
                    Some(WPARAM('é' as usize)),
                    Some(LPARAM(1)),
                );
            }
            // DefWindowProcW can post WM_CHAR rather than dispatching it inline.
            let timeout = cx
                .background_executor()
                .timer(std::time::Duration::from_secs(10));
            futures::select! {
                text = commits.next().fuse() => text,
                _ = timeout.fuse() => None,
            }
        },
    )?;
    assert_eq!(text.as_deref(), Some("é"));
    Ok(())
}

struct Commit(mpsc::UnboundedSender<String>);

impl InputHandler for Commit {
    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        _: &mut App,
    ) {
        let _ = self.0.unbounded_send(text.into());
    }
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut App,
    ) -> Option<UTF16Selection> {
        None
    }
    fn marked_text_range(&mut self, _: &mut Window, _: &mut App) -> Option<Range<usize>> {
        None
    }
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<String> {
        None
    }
    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        _: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        _: &mut App,
    ) {
    }
    fn unmark_text(&mut self, _: &mut Window, _: &mut App) {}
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<Bounds<Pixels>> {
        None
    }
    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<usize> {
        None
    }
}

#[test]
fn ime_cancellation_only_removes_marked_text() -> anyhow::Result<()> {
    use windows::Win32::UI::Input::Ime::{GCS_COMPSTR, GCS_RESULTSTR};

    let platform = Rc::new(WindowsPlatform::for_window_tests()?);
    let (clears, missing, composing, committed, combined) = inspect_window_on(
        platform.clone(),
        WindowBounds::Windowed,
        None,
        async move |cx, hwnd, _| {
            let inner = platform.window_for_test(hwnd).unwrap();
            let edit = |flags: u32, text: Option<&str>, marked: Option<Range<usize>>| {
                let (send, mut edits) = mpsc::unbounded();
                // The field either still marks "kana" or has ended composition
                // and selected "ABC" before the IME clears its text.
                let repeat_cancel = text == Some("") && marked.is_none();
                let field = TextInput {
                    send,
                    text: "kanaABCDE".encode_utf16().collect(),
                    selected: if marked.is_some() { 4..4 } else { 4..7 },
                    marked,
                };
                inner
                    .state
                    .input_handler
                    .set(Some(PlatformInputHandler::new(cx.clone(), Box::new(field))));
                // Supply IMM's response independently of installed input methods.
                let handled = inner.handle_ime_composition_inner(
                    LPARAM(flags as isize),
                    |kind| {
                        assert_ne!(kind.0 & flags, 0);
                        if kind == GCS_COMPSTR && flags & GCS_RESULTSTR.0 != 0 {
                            return Some(Vec::new());
                        }
                        text.map(|text| text.encode_utf16().collect())
                    },
                    || None,
                );
                if repeat_cancel {
                    inner.handle_msg(hwnd, WM_IME_COMPOSITION, WPARAM(0), LPARAM(0));
                }
                inner.handle_msg(hwnd, WM_CHAR, WPARAM('Ж' as usize), LPARAM(1));
                let mut changes = Vec::new();
                while let Ok(change) = edits.try_recv() {
                    changes.push(change);
                }
                (handled, changes)
            };
            (
                [0, GCS_COMPSTR.0]
                    .map(|flags| [Some(0..4), None].map(|marked| edit(flags, Some(""), marked))),
                edit(GCS_COMPSTR.0, None, None),
                edit(GCS_COMPSTR.0, Some("新"), None),
                edit(GCS_RESULTSTR.0, Some("新"), None),
                edit(GCS_RESULTSTR.0 | GCS_COMPSTR.0, Some("新"), Some(0..4)),
            )
        },
    )?;
    for [active, ended] in clears {
        assert_eq!(active.0, Some(0));
        assert_eq!(active.1, ["ABCDE", "ЖABCDE"]);
        assert_eq!(ended.0, Some(0));
        assert_eq!(ended.1, ["kanaЖDE"]);
    }
    assert_eq!(missing.0, None);
    assert_eq!(missing.1, ["kanaЖDE"]);
    assert_eq!(composing.0, Some(0));
    assert_eq!(composing.1, ["kana新DE", "kanaЖDE"]);
    assert_eq!(committed.0, Some(0));
    assert_eq!(committed.1, ["kana新DE", "kana新ЖDE"]);
    assert_eq!(combined.0, Some(0));
    assert_eq!(combined.1, ["新ABCDE", "新ЖABCDE"]);
    Ok(())
}

struct TextInput {
    send: mpsc::UnboundedSender<String>,
    text: Vec<u16>,
    selected: Range<usize>,
    marked: Option<Range<usize>>,
}

impl InputHandler for TextInput {
    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        _: &mut App,
    ) {
        let range = range
            .or(self.marked.take())
            .unwrap_or(self.selected.clone());
        let end = range.start + text.encode_utf16().count();
        self.text.splice(range, text.encode_utf16());
        self.selected = end..end;
        let _ = self
            .send
            .unbounded_send(String::from_utf16(&self.text).unwrap());
    }
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut App,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.selected.clone(),
            reversed: false,
        })
    }
    fn marked_text_range(&mut self, _: &mut Window, _: &mut App) -> Option<Range<usize>> {
        self.marked.clone()
    }
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<String> {
        None
    }
    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.replace_text_in_range(range, text, window, cx);
        let end = self.selected.end;
        self.marked = (!text.is_empty()).then(|| end - text.encode_utf16().count()..end);
    }
    fn unmark_text(&mut self, _: &mut Window, _: &mut App) {
        self.marked = None;
    }
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<Bounds<Pixels>> {
        None
    }
    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<usize> {
        None
    }
}

/// Drags `global` over the window, then drops it there or leaves, depending on `drop`.
/// Returns the effect that each step answered and the input events that the window got.
fn drag_over_window(
    inner: &Rc<WindowsWindowInner>,
    format: CLIPBOARD_FORMAT,
    global: Owned<HGLOBAL>,
    drop: bool,
) -> windows::core::Result<(Vec<DROPEFFECT>, Vec<PlatformInput>)> {
    let events = Rc::new(RefCell::new(Vec::new()));
    let previous = inner.state.callbacks.input.replace(Some(Box::new({
        let events = events.clone();
        move |event| {
            events.borrow_mut().push(event);
            DispatchEventResult {
                propagate: false,
                default_prevented: false,
            }
        }
    })));
    let target: IDropTarget = WindowsDragDropHandler::new(inner.clone()).into();
    let position = POINTL { x: 64, y: 80 };
    let mut effects = Vec::new();
    // SAFETY: `format` and `medium` describe `global`, a valid moveable global. A successful
    // `SetData` takes ownership of it. The effect outlives each synchronous call.
    unsafe {
        let data: IDataObject = SHCreateDataObject(None, None, None::<&IDataObject>)?;
        let format = FORMATETC {
            cfFormat: format.0,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as _,
        };
        let medium = STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as _,
            u: STGMEDIUM_0 { hGlobal: *global },
            pUnkForRelease: ManuallyDrop::new(None),
        };
        data.SetData(&format, &medium, true)?;
        std::mem::forget(global);

        let mut effect = DROPEFFECT_COPY;
        target.DragEnter(&data, MK_LBUTTON, position, &mut effect)?;
        effects.push(effect);
        effect = DROPEFFECT_COPY;
        target.DragOver(MK_LBUTTON, position, &mut effect)?;
        effects.push(effect);
        if drop {
            effect = DROPEFFECT_COPY;
            target.Drop(&data, MK_LBUTTON, position, &mut effect)?;
            effects.push(effect);
        } else {
            target.DragLeave()?;
        }
    }
    inner.state.callbacks.input.set(previous);
    Ok((effects, events.take()))
}

#[test]
fn drags_with_an_empty_file_list_are_refused() -> anyhow::Result<()> {
    use windows::Win32::{
        System::Memory::{GlobalLock, GlobalUnlock},
        UI::Shell::DROPFILES,
    };

    let (effects, events) = with_custom_title_bar(|_, hwnd, _, platform| -> anyhow::Result<_> {
        let inner = platform.window_for_test(hwnd).unwrap();
        let size = std::mem::size_of::<DROPFILES>();
        // SAFETY: The zeroed allocation holds the header and two terminating
        // UTF-16 zeros. We finish writing the header before unlocking it.
        let files = unsafe {
            let global = Owned::new(GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, size + 4)?);
            let ptr = GlobalLock(*global);
            anyhow::ensure!(!ptr.is_null(), "GlobalLock returned null");
            ptr.cast::<DROPFILES>().write(DROPFILES {
                pFiles: size as u32,
                fWide: true.into(),
                ..Default::default()
            });
            GlobalUnlock(*global).ok();
            global
        };
        Ok(drag_over_window(&inner, CF_HDROP, files, true)?)
    })??;
    assert_eq!(effects, [DROPEFFECT_NONE; 3]);
    assert!(events.is_empty(), "{events:?}");
    Ok(())
}

#[test]
fn drags_without_files_are_refused() -> anyhow::Result<()> {
    let (dropped, left) = with_custom_title_bar(|_, hwnd, _, platform| {
        let inner = platform.window_for_test(hwnd).unwrap();
        let drag_text = |drop| {
            // SAFETY: The zeroed allocation holds an empty null-terminated UTF-16 string.
            let text = unsafe { Owned::new(GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, 2)?) };
            drag_over_window(&inner, CF_UNICODETEXT, text, drop)
        };
        (drag_text(true), drag_text(false))
    })?;
    let (effects, events) = dropped?;
    assert_eq!(effects, [DROPEFFECT_NONE; 3]);
    assert!(events.is_empty(), "{events:?}");
    let (effects, events) = left?;
    assert_eq!(effects, [DROPEFFECT_NONE; 2]);
    assert!(events.is_empty(), "{events:?}");
    Ok(())
}

#[test]
fn drags_with_files_are_accepted() -> anyhow::Result<()> {
    let path = PathBuf::from(r"C:\Temp\file.txt");
    let dragged = path.clone();
    let (dropped, left) = with_custom_title_bar(move |_, hwnd, _, platform| {
        let inner = platform.window_for_test(hwnd).unwrap();
        let drag_file = |drop| {
            let files = drop_files_global(&FileDragPaths::new([(dragged.clone(), false)])).unwrap();
            drag_over_window(&inner, CF_HDROP, files, drop)
        };
        (drag_file(true), drag_file(false))
    })?;
    let (effects, events) = dropped?;
    assert_eq!(effects, [DROPEFFECT_COPY; 3]);
    assert!(
        matches!(
            events.as_slice(),
            [
                PlatformInput::FileDrop(FileDropEvent::Entered { paths, .. }),
                PlatformInput::FileDrop(FileDropEvent::Pending { .. }),
                PlatformInput::FileDrop(FileDropEvent::Submit { .. }),
            ] if paths.paths() == [path]
        ),
        "{events:?}"
    );
    let (effects, events) = left?;
    assert_eq!(effects, [DROPEFFECT_COPY; 2]);
    assert!(
        matches!(
            events.as_slice(),
            [
                PlatformInput::FileDrop(FileDropEvent::Entered { .. }),
                PlatformInput::FileDrop(FileDropEvent::Pending { .. }),
                PlatformInput::FileDrop(FileDropEvent::Exited),
            ]
        ),
        "{events:?}"
    );
    Ok(())
}
