//! Only run by linux-window-tests.sh on a private Xvfb or Sway display.
use super::{LinuxPlatform, display_mode_tests::run_app};
use async_process::Command;
use futures::{
    FutureExt, StreamExt,
    channel::{mpsc, oneshot},
};
use gpui::{
    App, AsyncApp, ClipboardItem, FocusHandle, Image, ImageFormat, KeyBinding, MouseButton, Pixels,
    Point, ScrollDelta, ScrollSource, Window, WindowHandle, WindowOptions, WindowVisibility,
    WindowingModes, div, point, prelude::*, px,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeSet,
    rc::Rc,
    time::Duration,
};

mod compose;
#[cfg(feature = "x11")]
mod file_drop;

thread_local! {
    static NEEDLESS_LIBRARIES: RefCell<BTreeSet<String>> = const { RefCell::new(BTreeSet::new()) };
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_input_and_clipboard() {
    #[cfg(feature = "x11")]
    if std::env::var("GPUI_TEST_COMPOSITOR").as_deref() == Ok("X11") {
        // Take cursors from the X server's font, in case no cursor theme is installed.
        super::change_environment("XCURSOR_THEME", Some("core"));
    }
    run_app(Rc::new(LinuxPlatform::new(WindowingModes::all())), |cx| {
        Box::pin(async move {
            let timeout = cx.background_executor().timer(Duration::from_secs(30));
            futures::select! {
                _ = exercise_display(cx).fuse() => {},
                _ = timeout.fuse() => panic!("timed out waiting for display events"),
            }
        })
    });
    // Not checked in the app, because a panic there can crash in the Wayland teardown.
    let libraries = NEEDLESS_LIBRARIES.take();
    assert!(libraries.is_empty(), "loaded {libraries:?} without a GPU");
    #[cfg(feature = "x11")]
    if std::env::var("GPUI_TEST_COMPOSITOR").as_deref() == Ok("X11") {
        check_refresh_rate_after_mode_change();
    }
}

// The monitor's refresh rate changes in its settings, or a laptop is docked.
#[cfg(feature = "x11")]
fn check_refresh_rate_after_mode_change() {
    use crate::linux::{LinuxCommon, X11Connection};
    use gpui::{Bounds, Empty, GraphicalEnvironment, WindowBounds, WindowKind, WindowParams, size};
    use x11rb::{
        connection::Connection as _,
        protocol::randr::{ConnectionExt as _, ModeInfo, SetConfig},
    };

    let mut event_loop = calloop::EventLoop::try_new().unwrap();
    let (common, _main, _power) = LinuxCommon::new(event_loop.get_signal());
    let client = X11Connection::attach(
        event_loop.handle(),
        Rc::new(RefCell::new(common)),
        &GraphicalEnvironment::detect(),
    )
    .unwrap();
    let params = WindowParams {
        window_bounds: WindowBounds::Windowed(Bounds::new(
            Point::default(),
            size(px(100.), px(100.)),
        )),
        titlebar: None,
        kind: WindowKind::Normal,
        is_movable: true,
        app_owns_titlebar_drag: false,
        is_resizable: true,
        is_minimizable: true,
        focus: false,
        show: true,
        icon: None,
        display_id: None,
        app_id: None,
        window_min_size: None,
    };
    let handle = WindowHandle::<Empty>::new(1.into());
    let mut window = client.open_window(handle.into(), params).unwrap();
    window.map_window().unwrap();
    let RawWindowHandle::Xcb(raw) = window.window_handle().unwrap().as_raw() else {
        panic!("expected an XCB window");
    };
    let mut wait_for = |wanted: &dyn Fn(Duration) -> bool| {
        for _ in 0..500 {
            event_loop
                .dispatch(Some(Duration::from_millis(10)), &mut ())
                .unwrap();
            if let Some(interval) = client.refresh_interval(raw.window.get())
                && wanted(interval)
            {
                break;
            }
        }
        client.refresh_interval(raw.window.get()).unwrap()
    };
    let before = wait_for(&|_| true);

    let (connection, screen) = x11rb::connect(None).unwrap();
    let root = connection.setup().roots[screen].root;
    let resources = connection
        .randr_get_screen_resources_current(root)
        .unwrap()
        .reply()
        .unwrap();
    let crtc = resources.crtcs[0];
    let timestamp = resources.config_timestamp;
    let monitor = connection
        .randr_get_crtc_info(crtc, timestamp)
        .unwrap()
        .reply()
        .unwrap();
    let (htotal, vtotal) = (monitor.width + 320, monitor.height + 38);
    let name = b"gpui-test-144hz";
    let mode = ModeInfo {
        width: monitor.width,
        height: monitor.height,
        dot_clock: u32::from(htotal) * u32::from(vtotal) * 144,
        htotal,
        vtotal,
        name_len: name.len() as u16,
        ..Default::default()
    };
    let mode = connection
        .randr_create_mode(root, mode, name)
        .unwrap()
        .reply()
        .unwrap()
        .mode;
    for &output in &monitor.outputs {
        connection
            .randr_add_output_mode(output, mode)
            .unwrap()
            .check()
            .unwrap();
    }
    let show = |mode| {
        let reply = connection
            .randr_set_crtc_config(
                crtc,
                0,
                timestamp,
                monitor.x,
                monitor.y,
                mode,
                monitor.rotation,
                &monitor.outputs,
            )
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(reply.status, SetConfig::SUCCESS);
    };
    let at_144_hz = Duration::from_micros(1_000_000 / 144);
    assert_ne!(before, at_144_hz);
    show(mode);
    let after = wait_for(&|interval| interval == at_144_hz);
    show(monitor.mode);
    for &output in &monitor.outputs {
        connection
            .randr_delete_output_mode(output, mode)
            .unwrap()
            .check()
            .unwrap();
    }
    connection
        .randr_destroy_mode(mode)
        .unwrap()
        .check()
        .unwrap();
    assert_eq!(after, at_144_hz);
}

async fn exercise_display(cx: &mut AsyncApp) {
    // Neither --ignored nor the window manager opt-in authorizes global input.
    let compositor = cx.update(|cx| cx.compositor_name());
    let display = match compositor {
        "X11" => "DISPLAY",
        "Wayland" => "WAYLAND_DISPLAY",
        other => panic!("unexpected compositor {other}"),
    };
    assert_eq!(std::env::var("GPUI_TEST_COMPOSITOR").unwrap(), compositor);
    assert_eq!(
        std::env::var("GPUI_TEST_ISOLATED_DISPLAY").unwrap(),
        std::env::var(display).unwrap()
    );

    let (events, mut received) = mpsc::unbounded();
    let handle = open_window(cx, point(px(40.), px(40.)), move |focus| Probe {
        focus,
        events,
        copy: None,
    })
    .await;
    NEEDLESS_LIBRARIES.set(needless_libraries());
    let image = Image::from_bytes(ImageFormat::PNG, PNG.to_vec());
    let mixed = ClipboardItem {
        entries: vec![image.clone().into(), TEXT.to_owned().into()],
    };
    let text_target = ("UTF8_STRING", TEXT.as_bytes());
    let image_target = ("image/png", PNG);
    for (item, targets) in [
        (ClipboardItem::new_string(TEXT.into()), &[text_target][..]),
        (ClipboardItem::new_image(&image), &[image_target][..]),
        (mixed, &[image_target, text_target][..]),
    ] {
        handle
            .update(cx, |probe, _, _| probe.copy = Some(item))
            .unwrap();
        press_keys(handle, &["F8"], cx).await;
        assert_eq!(received.next().await, Some(Event::Down("f8".into(), false)));
        assert_eq!(received.next().await, Some(Event::Up("f8".into())));
        for &(target, expected) in targets {
            assert_eq!(paste(compositor, target).await, expected);
        }
    }
    if compositor == "X11" {
        // TARGETS lists both names whenever it lists UTF8_STRING.
        for target in ["text/plain;charset=utf-8", "text/plain;charset=UTF-8"] {
            assert_eq!(paste(compositor, target).await, TEXT.as_bytes());
        }
        #[cfg(feature = "x11")]
        check_oversized_paste(cx).await;
        #[cfg(feature = "x11")]
        check_multiple_targets(cx);
        check_selection(cx);
        #[cfg(feature = "x11")]
        check_input_region(handle, cx);
        #[cfg(feature = "x11")]
        check_display_resize(handle, cx);
        #[cfg(feature = "x11")]
        check_failed_dialog(handle, &mut received, cx).await;
        #[cfg(feature = "x11")]
        check_held_key(handle, &mut received, cx).await;
        #[cfg(feature = "x11")]
        check_incremental_paste(cx).await;
        #[cfg(feature = "x11")]
        check_attention(handle, &mut received, cx).await;
        #[cfg(feature = "x11")]
        check_keyboard_grab(handle, &mut received, cx).await;
        check_pointer(handle, &mut received, cx).await;
        #[cfg(feature = "x11")]
        check_pointer_grab(handle, &mut received, cx).await;
        check_minimize_without_unmapping(cx).await;
        #[cfg(feature = "x11")]
        check_arrow_cursor(cx).await;
        #[cfg(feature = "x11")]
        file_drop::check(cx).await;
    }
    handle
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
    compose::check(cx).await;
    check_shifted_digit_bindings(cx).await;
}

/// GL and Mesa's Vulkan drivers for GPUs, as far as they are loaded although lavapipe draws the
/// window because this machine has no GPU. GL could only offer another software renderer.
fn needless_libraries() -> BTreeSet<String> {
    let mut nodes = std::fs::read_dir("/sys/class/drm")
        .into_iter()
        .flatten()
        .flatten();
    let has_gpu = std::path::Path::new("/dev/dxg").exists()
        || nodes.any(|node| node.file_name().to_string_lossy().starts_with("renderD"));
    // Other systems don't have this file.
    let mapped = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
    if has_gpu || !mapped.contains("libvulkan_lvp") {
        return BTreeSet::new();
    }
    let files = mapped.lines().filter_map(|line| line.rsplit('/').next());
    // Vulkan loaders before 1.3.234, such as the one of Ubuntu 22.04, can't skip drivers.
    let loader = files
        .clone()
        .find_map(|file| file.strip_prefix("libvulkan.so.1.3.")?.parse::<u32>().ok());
    let skips_drivers = loader.is_none_or(|version| version >= 234);
    files
        .filter(|file| {
            let is_driver = file.starts_with("libvulkan_") && !file.starts_with("libvulkan_lvp");
            file.starts_with("libEGL") || skips_drivers && is_driver
        })
        .map(str::to_owned)
        .collect()
}

#[cfg(feature = "x11")]
fn check_input_region(handle: WindowHandle<Probe>, cx: &mut AsyncApp) {
    use x11rb::protocol::shape;

    let (connection, _) = x11rb::connect(None).unwrap();
    let id = x11_window(handle, cx).parse().unwrap();
    let input = || {
        shape::get_rectangles(&connection, id, shape::SK::INPUT)
            .unwrap()
            .reply()
            .unwrap()
            .rectangles
            .into_iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect::<Vec<_>>()
    };
    let original = input();
    handle
        .update(cx, |_, window, _| {
            let rect = gpui::Bounds::new(point(px(12.), px(8.)), gpui::size(px(80.), px(40.)));
            window.set_input_region(Some(&[rect]));
            let device = rect.to_device_pixels(window.scale_factor());
            assert_eq!(
                input(),
                [(
                    device.origin.x.0 as i16,
                    device.origin.y.0 as i16,
                    device.size.width.0 as u16,
                    device.size.height.0 as u16,
                )]
            );
            window.set_input_region(Some(&[]));
            assert!(input().is_empty());
            window.set_input_region(None);
            assert_eq!(input(), original);
        })
        .unwrap();
}

// A smaller mode, a rotation or another monitor resizes the X screen while the app runs.
#[cfg(feature = "x11")]
fn check_display_resize(handle: WindowHandle<Probe>, cx: &mut AsyncApp) {
    use x11rb::{
        connection::Connection as _,
        protocol::randr::{ConnectionExt as _, SetConfig},
    };

    let (connection, screen) = x11rb::connect(None).unwrap();
    let screen = &connection.setup().roots[screen];
    let (width, height) = (screen.width_in_pixels, screen.height_in_pixels);
    let resources = connection
        .randr_get_screen_resources_current(screen.root)
        .unwrap()
        .reply()
        .unwrap();
    let crtc = resources.crtcs[0];
    let timestamp = resources.config_timestamp;
    let monitor = connection
        .randr_get_crtc_info(crtc, timestamp)
        .unwrap()
        .reply()
        .unwrap();
    let show = |mode, outputs: &[u32]| {
        let rotation = monitor.rotation;
        let reply = connection
            .randr_set_crtc_config(crtc, 0, timestamp, 0, 0, mode, rotation, outputs)
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(reply.status, SetConfig::SUCCESS);
    };
    let resize = |width, height| {
        connection
            .randr_set_screen_size(screen.root, width, height, 270, 200)
            .unwrap()
            .check()
            .unwrap();
    };
    let reported = |cx: &mut AsyncApp| {
        let size = handle.update(cx, |_, window, cx| {
            let bounds = window.display(cx).unwrap().bounds();
            bounds.size.to_device_pixels(window.scale_factor())
        });
        let size = size.unwrap();
        (size.width.0 as u16, size.height.0 as u16)
    };

    assert_eq!(reported(cx), (width, height));
    // The screen can't be smaller than what a monitor shows of it.
    show(x11rb::NONE, &[]);
    resize(width - 100, height - 60);
    let resized = reported(cx);
    resize(width, height);
    show(monitor.mode, &monitor.outputs);
    assert_eq!(resized, (width - 100, height - 60));
}

#[cfg(feature = "x11")]
async fn check_failed_dialog(
    handle: WindowHandle<Probe>,
    received: &mut mpsc::UnboundedReceiver<Event>,
    cx: &mut AsyncApp,
) {
    // The icon does not fit in an X11 request, so the dialog cannot be created.
    let icon = gpui::BgraImage::from_bgra(2048, 2048, vec![0; 2048 * 2048 * 4]).unwrap();
    let options = WindowOptions {
        kind: gpui::WindowKind::Dialog,
        icon: Some(std::sync::Arc::new(icon)),
        ..Default::default()
    };
    let dialog = cx
        .open_window(options, |_, cx| cx.new(|_| gpui::Empty))
        .await;
    assert!(dialog.is_err());

    press_keys(handle, &["F8"], cx).await;
    assert_eq!(received.next().await, Some(Event::Down("f8".into(), false)));
    assert_eq!(received.next().await, Some(Event::Up("f8".into())));
}

#[cfg(feature = "x11")]
async fn check_held_key(
    handle: WindowHandle<Probe>,
    events: &mut mpsc::UnboundedReceiver<Event>,
    cx: &mut AsyncApp,
) {
    use x11rb::protocol::xproto::{
        ConnectionExt as _, EventMask, InputFocus, KEY_PRESS_EVENT, KEY_RELEASE_EVENT,
        KeyPressEvent,
    };

    let id = x11_window(handle, cx);
    let xdotool = async |args: &[&str]| {
        let status = Command::new("xdotool").args(args).status().await.unwrap();
        assert!(status.success());
    };
    xdotool(&["windowfocus", &id, "keydown", "F8"]).await;
    assert_eq!(events.next().await, Some(Event::Down("f8".into(), false)));
    // The server repeats a key that stays down.
    for _ in 0..20 {
        assert_eq!(events.next().await, Some(Event::Down("f8".into(), true)));
    }

    // Release it while nothing has the focus, so the window misses the release.
    let (connection, _) = x11rb::connect(None).unwrap();
    connection
        .set_input_focus(InputFocus::NONE, x11rb::NONE, x11rb::CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    xdotool(&["keyup", "F8"]).await;

    press_keys(handle, &["F8"], cx).await;
    let mut event = events.next().await;
    // Skip the repeats sent before the focus moved.
    while event == Some(Event::Down("f8".into(), true)) {
        event = events.next().await;
    }
    assert_eq!(event, Some(Event::Down("f8".into(), false)));
    assert_eq!(events.next().await, Some(Event::Up("f8".into())));

    // Queue both releases before yielding to the event loop. On Xvfb's US
    // keymap, 38 is A and 56 is B.
    let window = id.parse().unwrap();
    for (response_type, detail) in [
        (KEY_PRESS_EVENT, 38),
        (KEY_PRESS_EVENT, 56),
        (KEY_RELEASE_EVENT, 56),
        (KEY_RELEASE_EVENT, 38),
        (KEY_PRESS_EVENT, 56),
        (KEY_RELEASE_EVENT, 56),
    ] {
        let key = KeyPressEvent {
            response_type,
            detail,
            event: window,
            ..Default::default()
        };
        connection
            .send_event(false, window, EventMask::NO_EVENT, key)
            .unwrap()
            .check()
            .unwrap();
    }
    assert_eq!(events.next().await, Some(Event::Down("a".into(), false)));
    assert_eq!(events.next().await, Some(Event::Down("b".into(), false)));
    assert_eq!(events.next().await, Some(Event::Up("b".into())));
    assert_eq!(events.next().await, Some(Event::Up("a".into())));
    assert_eq!(events.next().await, Some(Event::Down("b".into(), false)));
    assert_eq!(events.next().await, Some(Event::Up("b".into())));
}

// Window managers and launchers grab the keyboard for their shortcuts. The focus only moves if
// they also set it.
#[cfg(feature = "x11")]
async fn check_keyboard_grab(
    handle: WindowHandle<Probe>,
    events: &mut mpsc::UnboundedReceiver<Event>,
    cx: &mut AsyncApp,
) {
    use x11rb::{
        connection::Connection as _,
        protocol::xproto::{ConnectionExt as _, GrabMode, GrabStatus, InputFocus},
    };

    let id = x11_window(handle, cx);
    let xdotool = async |args: &[&str]| {
        let status = Command::new("xdotool").args(args).status().await.unwrap();
        assert!(status.success());
    };
    let (connection, screen) = x11rb::connect(None).unwrap();
    let root = connection.setup().roots[screen].root;
    let (send, mut activations) = mpsc::unbounded();
    let _subscription = handle
        .update(cx, |_, window, cx| {
            cx.observe_window_activation(window, move |_, window, cx| {
                let is_reported = cx.active_window() == Some(handle.into());
                let _ = send.unbounded_send((window.is_window_active(), is_reported));
            })
        })
        .unwrap();

    for (move_focus, expected) in [
        (false, &[][..]),
        (true, &[(false, false), (true, true)][..]),
    ] {
        xdotool(&["windowfocus", &id, "keydown", "F8"]).await;
        assert_eq!(events.next().await, Some(Event::Down("f8".into(), false)));
        let mode = GrabMode::ASYNC;
        let grab = connection
            .grab_keyboard(false, root, x11rb::CURRENT_TIME, mode, mode)
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(grab.status, GrabStatus::SUCCESS);
        if move_focus {
            connection
                .set_input_focus(InputFocus::NONE, x11rb::NONE, x11rb::CURRENT_TIME)
                .unwrap()
                .check()
                .unwrap();
        }
        // The release goes to the client that holds the grab.
        xdotool(&["keyup", "F8"]).await;
        connection
            .ungrab_keyboard(x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();

        press_keys(handle, &["F8"], cx).await;
        let mut event = events.next().await;
        // Skip the repeats sent before the grab.
        while event == Some(Event::Down("f8".into(), true)) {
            event = events.next().await;
        }
        assert_eq!(event, Some(Event::Down("f8".into(), false)));
        assert_eq!(events.next().await, Some(Event::Up("f8".into())));
        let changes: Vec<_> = std::iter::from_fn(|| activations.try_recv().ok()).collect();
        assert_eq!(changes, expected, "focus moved: {move_focus}");
    }
}

// Many window managers, such as Openbox, don't report the focus in `_NET_WM_STATE`. The display
// has no window manager here, so nothing reports it.
#[cfg(feature = "x11")]
async fn check_attention(
    handle: WindowHandle<Probe>,
    events: &mut mpsc::UnboundedReceiver<Event>,
    cx: &mut AsyncApp,
) {
    use x11rb::protocol::xproto::{ConnectionExt as _, InputFocus};

    let (connection, _) = x11rb::connect(None).unwrap();
    let id = x11_window(handle, cx).parse().unwrap();
    let request_attention = |cx: &mut AsyncApp| {
        handle
            .update(cx, |_, window, _| window.request_attention())
            .unwrap();
    };
    let is_urgent = || {
        let hints = x11rb::properties::WmHints::get(&connection, id).unwrap();
        hints.reply().unwrap().is_some_and(|hints| hints.urgent)
    };

    press_keys(handle, &["F8"], cx).await;
    assert_eq!(events.next().await, Some(Event::Down("f8".into(), false)));
    assert_eq!(events.next().await, Some(Event::Up("f8".into())));
    request_attention(cx);
    assert!(!is_urgent(), "a focused window has the user's attention");

    connection
        .set_input_focus(InputFocus::NONE, x11rb::NONE, x11rb::CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    let (send, unfocused) = oneshot::channel();
    let mut send = Some(send);
    let subscription = handle
        .update(cx, |_, window, cx| {
            cx.observe_window_activation(window, move |_, _, _| {
                if let Some(send) = send.take() {
                    let _ = send.send(());
                }
            })
        })
        .unwrap();
    unfocused.await.unwrap();
    drop(subscription);
    request_attention(cx);
    assert!(is_urgent());
    press_keys(handle, &["F8"], cx).await;
    assert_eq!(events.next().await, Some(Event::Down("f8".into(), false)));
    assert_eq!(events.next().await, Some(Event::Up("f8".into())));
    assert!(!is_urgent(), "the focus did not withdraw the request");
}

const TEXT: &str = "GPUI\n世界 🦀";
const PNG: &[u8] = include_bytes!("../../../../gpui/examples/image/app-icon.png");

// Ask a second client for the bytes, not GPUI's cached selection.
async fn paste(compositor: &str, target: &str) -> Vec<u8> {
    let output = if compositor == "Wayland" {
        Command::new("wl-paste")
            .args(["--no-newline", "--type", target])
            .output()
            .await
    } else {
        Command::new("xclip")
            .args(["-selection", "clipboard", "-out", "-target", target])
            .output()
            .await
    }
    .unwrap();
    assert!(
        output.status.success(),
        "{target}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[cfg(feature = "x11")]
async fn check_oversized_paste(cx: &mut AsyncApp) {
    use x11rb::connection::RequestConnection as _;

    let (connection, _) = x11rb::connect(None).unwrap();
    // Too long to be sent to another client in one request.
    let oversized = "a".repeat(connection.maximum_request_bytes());
    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string(oversized)));
    let output = Command::new("xclip")
        .args(["-selection", "clipboard", "-out", "-target", "UTF8_STRING"])
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());

    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string(TEXT.into())));
    assert_eq!(paste("X11", "UTF8_STRING").await, TEXT.as_bytes());
}

// Clipboard managers request all targets at once to save the clipboard of an application.
#[cfg(feature = "x11")]
fn check_multiple_targets(cx: &mut AsyncApp) {
    use std::time::Instant;
    use x11rb::{
        connection::Connection as _,
        protocol::{
            Event as XEvent,
            xproto::{AtomEnum, ConnectionExt as _, CreateWindowAux, PropMode, WindowClass},
        },
        wrapper::ConnectionExt as _,
    };

    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string(TEXT.into())));
    let (connection, screen) = x11rb::connect(None).unwrap();
    let window = connection.generate_id().unwrap();
    connection
        .create_window(
            0,
            window,
            connection.setup().roots[screen].root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new(),
        )
        .unwrap();
    let atom = |name: &str| {
        let cookie = connection.intern_atom(false, name.as_bytes()).unwrap();
        cookie.reply().unwrap().atom
    };
    let multiple = atom("MULTIPLE");
    let text = atom("UTF8_STRING");
    let image = atom("image/png");
    connection
        .change_property32(
            PropMode::REPLACE,
            window,
            multiple,
            atom("ATOM_PAIR"),
            &[image, image, text, text],
        )
        .unwrap();
    let clipboard = atom("CLIPBOARD");
    let request = |property| {
        connection
            .convert_selection(window, clipboard, multiple, property, x11rb::CURRENT_TIME)
            .unwrap();
        connection.flush().unwrap();
        let asked = Instant::now();
        loop {
            if let Some(XEvent::SelectionNotify(event)) = connection.poll_for_event().unwrap() {
                break event.property;
            }
            assert!(asked.elapsed() < Duration::from_secs(5), "no answer");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    // A request without a list fails alone. The clipboard keeps answering.
    assert_eq!(request(x11rb::NONE), x11rb::NONE);
    assert_eq!(request(multiple), multiple, "the request failed");

    let read = |property| {
        let cookie = connection.get_property(false, window, property, AtomEnum::ANY, 0, 1024);
        cookie.unwrap().reply().unwrap()
    };
    assert_eq!(read(text).value, TEXT.as_bytes());
    let converted = read(multiple).value32().unwrap().collect::<Vec<_>>();
    assert_eq!(converted, [x11rb::NONE, image, text, text]);
}

#[derive(Debug, PartialEq)]
enum Event {
    Down(String, bool),
    Up(String),
    Press(Point<i32>, usize),
    Drag(Point<i32>, bool),
    Release(Point<i32>, bool, usize),
    Scroll(Point<i32>, ScrollSource, Point<f32>),
    PreciseScroll,
}

// XInput reports fractional coordinates for xdotool's integer device pixels.
fn device_point(position: Point<Pixels>, scale: f32) -> Point<i32> {
    position.map(|v| (v.as_f32() * scale).round() as i32)
}

struct Probe {
    focus: FocusHandle,
    events: mpsc::UnboundedSender<Event>,
    copy: Option<ClipboardItem>,
}

impl Render for Probe {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                // Wayland needs a selection serial from a real input event.
                if let Some(item) = this.copy.take() {
                    cx.write_to_clipboard(item);
                }
                let _ = this
                    .events
                    .unbounded_send(Event::Down(event.keystroke.key.clone(), event.is_held));
                cx.stop_propagation();
            }))
            .on_key_up(cx.listener(|this, event: &gpui::KeyUpEvent, _, _| {
                let _ = this
                    .events
                    .unbounded_send(Event::Up(event.keystroke.key.clone()));
            }))
            .child(drag_target(self.events.clone()))
            .on_scroll(cx.listener(|this, event: &gpui::ScrollEvent, window, _| {
                let at = device_point(event.position, window.scale_factor());
                let _ = this.events.unbounded_send(match event.delta {
                    ScrollDelta::Lines(lines) => Event::Scroll(at, event.source, lines),
                    ScrollDelta::Pixels(_) => Event::PreciseScroll,
                });
            }))
    }
}

fn drag_target(events: mpsc::UnboundedSender<Event>) -> impl IntoElement {
    gpui::canvas(
        |bounds, window, _| window.insert_hitbox(bounds, gpui::HitboxBehavior::Normal),
        move |bounds, hitbox, window, _| {
            let presses = events.clone();
            window.on_mouse_event(move |event: &gpui::MouseDownEvent, phase, window, _| {
                if phase.bubble() && event.button == MouseButton::Left && hitbox.is_hovered(window)
                {
                    window.capture_pointer(hitbox.id);
                    let at = device_point(event.position, window.scale_factor());
                    let _ = presses.unbounded_send(Event::Press(at, event.click_count));
                }
            });
            let moves = events.clone();
            window.on_mouse_event(move |event: &gpui::MouseMoveEvent, phase, window, _| {
                if phase.bubble()
                    && event.pressed_button == Some(MouseButton::Left)
                    && !bounds.contains(&event.position)
                {
                    let _ = moves.unbounded_send(Event::Drag(
                        device_point(event.position, window.scale_factor()),
                        window.captured_hitbox().is_some(),
                    ));
                }
            });
            window.on_mouse_event(move |event: &gpui::MouseUpEvent, phase, window, _| {
                if phase.bubble() && event.button == MouseButton::Left {
                    let _ = events.unbounded_send(Event::Release(
                        device_point(event.position, window.scale_factor()),
                        window.captured_hitbox().is_some(),
                        event.click_count,
                    ));
                }
            });
        },
    )
    .size(px(96.))
}

async fn open_window<V: Render + 'static>(
    cx: &mut AsyncApp,
    origin: Point<Pixels>,
    build: impl FnOnce(FocusHandle) -> V + 'static,
) -> WindowHandle<V> {
    let (send, ready) = oneshot::channel();
    let options = WindowOptions {
        app_id: Some("gpui-native-test".into()),
        window_bounds: Some(gpui::WindowBounds::Windowed(gpui::Bounds::new(
            origin,
            gpui::size(px(360.), px(240.)),
        ))),
        show: true,
        focus: true,
        ..Default::default()
    };
    let handle = cx
        .open_window(options, move |window, cx| {
            let focus = cx.focus_handle();
            focus.focus(window, cx);
            // Wait until the compositor has received the first buffer.
            window.on_next_frame(move |window, _| {
                window.on_next_frame(move |_, _| {
                    let _ = send.send(());
                });
            });
            cx.new(|_| build(focus))
        })
        .await
        .unwrap();
    ready.await.unwrap();
    handle
}

// A window without a cursor of its own shows the one of the root window.
#[cfg(feature = "x11")]
async fn check_arrow_cursor(cx: &mut AsyncApp) {
    use x11rb::{
        connection::Connection as _,
        protocol::{
            xfixes::ConnectionExt as _,
            xproto::{ChangeWindowAttributesAux, ConnectionExt as _},
        },
    };

    let (connection, screen) = x11rb::connect(None).unwrap();
    connection
        .xfixes_query_version(5, 0)
        .unwrap()
        .reply()
        .unwrap();
    let shown_cursor = || {
        let reply = connection.xfixes_get_cursor_image().unwrap().reply();
        reply.unwrap().cursor_image
    };
    let root = connection.setup().roots[screen].root;
    let (font, cursor) = (
        connection.generate_id().unwrap(),
        connection.generate_id().unwrap(),
    );
    connection.open_font(font, b"cursor").unwrap();
    // The glyph of `XC_watch` and its mask.
    connection
        .create_glyph_cursor(
            cursor, font, font, 150, 151, 0, 0, 0, 0xffff, 0xffff, 0xffff,
        )
        .unwrap();
    let set_root_cursor = |cursor| {
        connection
            .change_window_attributes(root, &ChangeWindowAttributesAux::new().cursor(cursor))
            .unwrap()
            .check()
            .unwrap();
    };
    set_root_cursor(cursor);
    let status = Command::new("xdotool")
        .args(["mousemove", "600", "400"])
        .status()
        .await
        .unwrap();
    assert!(status.success());
    let root_cursor = shown_cursor();

    let handle = open_window(cx, point(px(440.), px(320.)), |_| gpui::EmptyView).await;
    let mut frames = 0;
    // The cursor is set with a frame that is drawn after the pointer entered the window.
    while frames < 3 {
        let (send, frame) = oneshot::channel();
        handle
            .update(cx, |_, window, _| {
                frames += usize::from(window.is_window_hovered());
                window.on_next_frame(move |_, _| {
                    let _ = send.send(());
                });
            })
            .unwrap();
        frame.await.unwrap();
    }
    assert!(shown_cursor() != root_cursor, "shows the root cursor");
    set_root_cursor(x11rb::NONE);
    handle
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
}

async fn check_pointer(
    handle: WindowHandle<Probe>,
    events: &mut mpsc::UnboundedReceiver<Event>,
    cx: &mut AsyncApp,
) {
    let scale = handle
        .update(cx, |_, window, _| window.scale_factor())
        .unwrap();
    let position = device_point(point(px(64.), px(80.)), scale);
    let end = device_point(point(px(160.), px(120.)), scale);
    let id = x11_window(handle, cx);
    // Click at the same local position in a different window before starting the drag.
    let other = open_window(cx, point(px(440.), px(320.)), |_| gpui::EmptyView).await;
    let other_id = x11_window(other, cx);
    let status = Command::new("xdotool")
        .args([
            "mousemove",
            "--window",
            &other_id,
            &position.x.to_string(),
            &position.y.to_string(),
        ])
        .args(["mousedown", "1", "mouseup", "1"])
        .args([
            "mousemove",
            "--window",
            &id,
            &position.x.to_string(),
            &position.y.to_string(),
        ])
        .args(["mousedown", "1"])
        .args([
            "mousemove",
            "--window",
            &id,
            &end.x.to_string(),
            &end.y.to_string(),
        ])
        .args(["mouseup", "1"])
        .args(["click", "4", "click", "5", "click", "6", "click", "7"])
        .args(["keydown", "shift", "click", "4", "click", "6", "click", "7"])
        .args(["keyup", "shift"])
        .status()
        .await
        .unwrap();
    assert!(status.success());
    assert_eq!(events.next().await, Some(Event::Press(position, 1)));
    assert_eq!(events.next().await, Some(Event::Drag(end, true)));
    assert_eq!(events.next().await, Some(Event::Release(end, true, 1)));
    other
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
    assert!(
        handle
            .update(cx, |_, window, _| window.captured_hitbox().is_none())
            .unwrap()
    );
    let lines = super::SCROLL_LINES;
    for delta in [
        point(0., lines),
        point(0., -lines),
        point(lines, 0.),
        point(-lines, 0.),
        // With Shift held.
        point(lines, 0.),
        point(lines, 0.),
        point(-lines, 0.),
    ] {
        assert_eq!(
            events.next().await,
            Some(Event::Scroll(end, ScrollSource::Pointer, delta))
        );
    }
}

// A window does not hear that the pointer crosses it while another client grabs the pointer, or
// while a button that was pressed elsewhere is held.
#[cfg(feature = "x11")]
async fn check_pointer_grab(
    handle: WindowHandle<Probe>,
    events: &mut mpsc::UnboundedReceiver<Event>,
    cx: &mut AsyncApp,
) {
    use x11rb::{
        connection::Connection as _,
        protocol::{
            xinput::{self, ConnectionExt as _, GrabOwner, XIEventMask},
            xproto::{ConnectionExt as _, CreateWindowAux, GrabMode, GrabStatus, WindowClass},
        },
    };

    let (send, mut other_events) = mpsc::unbounded();
    let other = open_window(cx, point(px(440.), px(40.)), move |focus| Probe {
        focus,
        events: send,
        copy: None,
    })
    .await;
    let xdotool = async |args: &[&str]| {
        let status = Command::new("xdotool").args(args).status().await.unwrap();
        assert!(status.success());
    };
    let ids = [handle, other].map(|handle| x11_window(handle, cx));
    let hovered = |cx: &mut AsyncApp| {
        [handle, other].map(|handle| {
            handle
                .update(cx, |_, window, _| window.is_window_hovered())
                .unwrap()
        })
    };

    xdotool(&["mousemove", "--window", &ids[0], "99", "99"]).await;
    press_keys(handle, &["F8"], cx).await;
    assert_eq!(events.next().await, Some(Event::Down("f8".into(), false)));
    assert_eq!(events.next().await, Some(Event::Up("f8".into())));
    assert_eq!(hovered(cx), [true, false]);

    let (connection, screen) = x11rb::connect(None).unwrap();
    let root = connection.setup().roots[screen].root;
    connection
        .xinput_xi_query_version(2, 0)
        .unwrap()
        .reply()
        .unwrap();
    // The ID of the first master pointer, which `xdotool` moves.
    const POINTER: u16 = 2;
    let grab = connection
        .xinput_xi_grab_device(
            root,
            x11rb::CURRENT_TIME,
            x11rb::NONE,
            POINTER,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            GrabOwner::NO_OWNER,
            &[0],
        )
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(grab.status, GrabStatus::SUCCESS);
    xdotool(&["mousemove", "--window", &ids[1], "99", "99"]).await;
    connection
        .xinput_xi_ungrab_device(x11rb::CURRENT_TIME, POINTER)
        .unwrap()
        .check()
        .unwrap();
    press_keys(other, &["F8"], cx).await;
    assert_eq!(
        other_events.next().await,
        Some(Event::Down("f8".into(), false))
    );
    assert_eq!(hovered(cx), [false, true]);

    // Press a button in a window of another client and release it over a GPUI window.
    let source = connection.generate_id().unwrap();
    connection
        .create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            source,
            root,
            440,
            320,
            200,
            200,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        )
        .unwrap();
    connection
        .xinput_xi_select_events(
            source,
            &[xinput::EventMask {
                deviceid: POINTER,
                mask: vec![XIEventMask::BUTTON_PRESS],
            }],
        )
        .unwrap();
    connection.map_window(source).unwrap().check().unwrap();
    let source = source.to_string();
    xdotool(&["mousemove", "--window", &source, "99", "99"]).await;
    xdotool(&["mousedown", "1"]).await;
    xdotool(&["mousemove", "--window", &ids[0], "99", "99"]).await;
    xdotool(&["mouseup", "1"]).await;
    press_keys(handle, &["F8"], cx).await;
    assert_eq!(events.next().await, Some(Event::Down("f8".into(), false)));
    assert_eq!(hovered(cx), [true, false]);

    other
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
}

struct CountRenders(Rc<Cell<usize>>);

impl Render for CountRenders {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.0.set(self.0.get() + 1);
        div().size_full()
    }
}

// Simulate a compositing window manager that keeps minimized windows mapped.
async fn check_minimize_without_unmapping(cx: &mut AsyncApp) {
    use WindowVisibility::{Hidden, Visible};

    let renders = Rc::new(Cell::new(0));
    let handle = open_window(cx, point(px(440.), px(40.)), {
        let renders = renders.clone();
        move |_| CountRenders(renders)
    })
    .await;
    let id = x11_window(handle, cx);
    let (send, mut changes) = mpsc::unbounded();
    let _subscription = handle
        .update(cx, |_, window, _| {
            window.observe_window_visibility(move |state, _, _| {
                let _ = send.unbounded_send(state);
            })
        })
        .unwrap();

    let set_state = async |args: &[&str]| {
        let status = Command::new("xprop")
            .args(["-id", &id, "-f", "_NET_WM_STATE", "32a"])
            .args(args)
            .status()
            .await
            .unwrap();
        assert!(status.success());
    };
    set_state(&["-set", "_NET_WM_STATE", "_NET_WM_STATE_HIDDEN"]).await;
    assert_eq!(changes.next().await, Some(Hidden));

    let (send, next_frame) = oneshot::channel();
    handle
        .update(cx, |_, window, _| {
            window.on_next_frame(move |window, _| {
                let visibility = window.visibility();
                let before = renders.get();
                window.on_next_frame(move |_, _| {
                    let _ = send.send((visibility, before, renders.get()));
                });
            });
        })
        .unwrap();

    // Remapping sends Expose before the window manager clears the hidden state.
    let status = Command::new("xdotool")
        .args(["windowunmap", "--sync", &id, "windowmap", "--sync", &id])
        .status()
        .await
        .unwrap();
    assert!(status.success());

    // Wait for a later MapNotify on the same connection so GPUI processes
    // the Expose while still hidden. Keep the windows apart so neither is
    // obscured.
    let other = open_window(cx, point(px(440.), px(320.)), |_| gpui::EmptyView).await;
    assert!(changes.try_recv().is_err(), "remapping ended minimization");

    set_state(&["-remove", "_NET_WM_STATE"]).await;
    assert_eq!(changes.next().await, Some(Visible));
    let (visibility, before, after) = next_frame.await.unwrap();
    assert_eq!(visibility, Visible, "received a frame while minimized");
    assert!(after > before, "did not repaint after a hidden Expose");
    for window in [gpui::AnyWindowHandle::from(handle), other.into()] {
        window
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
    }
}

// Offer the clipboard in segments, as an owner does with data too large to send at once.
#[cfg(feature = "x11")]
async fn check_incremental_paste(cx: &mut AsyncApp) {
    use x11rb::{
        connection::Connection as _,
        protocol::{
            Event as XEvent,
            xproto::{
                AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux,
                EventMask, PropMode, Property, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent,
                WindowClass,
            },
        },
        wrapper::ConnectionExt as _,
    };

    let (connection, screen) = x11rb::connect(None).unwrap();
    let window = connection.generate_id().unwrap();
    connection
        .create_window(
            0,
            window,
            connection.setup().roots[screen].root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new(),
        )
        .unwrap();
    let atom = |name: &str| {
        let cookie = connection.intern_atom(false, name.as_bytes()).unwrap();
        cookie.reply().unwrap().atom
    };
    let targets = atom("TARGETS");
    let text = atom("UTF8_STRING");
    let incr = atom("INCR");
    connection
        .set_selection_owner(window, atom("CLIPBOARD"), x11rb::CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();

    let owner = cx.background_executor().spawn(async move {
        let mut segments = [&b"first "[..], b"second", b""].into_iter();
        let mut transfer = None;
        loop {
            match connection.wait_for_event().unwrap() {
                XEvent::SelectionRequest(request) => {
                    let (requestor, property) = (request.requestor, request.property);
                    if request.target == targets {
                        connection
                            .change_property32(
                                PropMode::REPLACE,
                                requestor,
                                property,
                                AtomEnum::ATOM,
                                &[targets, text],
                            )
                            .unwrap();
                    } else {
                        // The requestor deletes the property to ask for each segment.
                        connection
                            .change_window_attributes(
                                requestor,
                                &ChangeWindowAttributesAux::new()
                                    .event_mask(EventMask::PROPERTY_CHANGE),
                            )
                            .unwrap();
                        connection
                            .change_property32(PropMode::REPLACE, requestor, property, incr, &[0])
                            .unwrap();
                        transfer = Some((requestor, property));
                    }
                    let notify = SelectionNotifyEvent {
                        response_type: SELECTION_NOTIFY_EVENT,
                        sequence: request.sequence,
                        time: request.time,
                        requestor,
                        selection: request.selection,
                        target: request.target,
                        property,
                    };
                    connection
                        .send_event(false, requestor, EventMask::NO_EVENT, notify)
                        .unwrap();
                }
                XEvent::PropertyNotify(event)
                    if event.state == Property::DELETE
                        && transfer == Some((event.window, event.atom)) =>
                {
                    let Some(segment) = segments.next() else {
                        break;
                    };
                    // The pause between segments is the behavior under test.
                    std::thread::sleep(Duration::from_millis(100));
                    // Wait for the server, so that closing cannot discard the last segment.
                    connection
                        .change_property8(
                            PropMode::REPLACE,
                            event.window,
                            event.atom,
                            text,
                            segment,
                        )
                        .unwrap()
                        .check()
                        .unwrap();
                    if segment.is_empty() {
                        break;
                    }
                }
                _ => {}
            }
            connection.flush().unwrap();
        }
    });

    let pasted = cx.update(|cx| cx.read_from_clipboard());
    assert_eq!(
        pasted.and_then(|item| item.text()).as_deref(),
        Some("first second")
    );
    owner.await;
}

gpui::actions!(display_tests, [ShiftedOne, ShiftedTwo]);

struct ShiftedDigits {
    focus: FocusHandle,
    pressed: mpsc::UnboundedSender<u32>,
}

impl Render for ShiftedDigits {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &ShiftedOne, _, _| {
                let _ = this.pressed.unbounded_send(1);
            }))
            .on_action(cx.listener(|this, _: &ShiftedTwo, _, _| {
                let _ = this.pressed.unbounded_send(2);
            }))
    }
}

async fn check_shifted_digit_bindings(cx: &mut AsyncApp) {
    fn load_bindings(cx: &mut App) {
        cx.clear_key_bindings();
        let one = KeyBinding::load("alt-shift-1", Box::new(ShiftedOne), None, false, None, cx);
        let two = KeyBinding::load("ctrl-shift-2", Box::new(ShiftedTwo), None, false, None, cx);
        cx.bind_keys([one.unwrap(), two.unwrap()]);
    }

    let (layout_changed, mut layouts) = mpsc::unbounded();
    let _reload = cx.update(|cx| {
        load_bindings(cx);
        cx.on_keyboard_layout_change(move |cx| {
            load_bindings(cx);
            let _ = layout_changed.unbounded_send(cx.keyboard_layout().name().to_owned());
        })
    });
    let (send, mut pressed) = mpsc::unbounded();
    let handle = open_window(cx, point(px(40.), px(40.)), move |focus| ShiftedDigits {
        focus,
        pressed: send,
    })
    .await;

    // wtype uploads a new keymap each time, so on Wayland every press also
    // needs the mapper of the new keymap.
    press_keys(handle, &["alt+shift+1"], cx).await;
    assert_eq!(pressed.next().await, Some(1));
    press_keys(handle, &["ctrl+shift+2"], cx).await;
    assert_eq!(pressed.next().await, Some(2));

    if cx.update(|cx| cx.compositor_name() == "X11") {
        // Shift+2 types `@` on the US layout and `"` on the German one.
        for (layout, variant, name) in [("de", "", "German"), ("us", "intl", "English")] {
            let status = Command::new("setxkbmap")
                .args(["-layout", layout, "-variant", variant])
                .status()
                .await
                .unwrap();
            assert!(status.success());
            while !layouts.next().await.unwrap().starts_with(name) {}
            press_keys(handle, &["ctrl+shift+2"], cx).await;
            assert_eq!(pressed.next().await, Some(2), "{layout}");
        }
    }
    handle
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
}

fn x11_window<V: gpui::Render + 'static>(handle: WindowHandle<V>, cx: &mut AsyncApp) -> String {
    handle
        .update(cx, |_, window, _| {
            let RawWindowHandle::Xcb(raw) =
                HasWindowHandle::window_handle(window).unwrap().as_raw()
            else {
                panic!("expected an XCB window");
            };
            raw.window.to_string()
        })
        .unwrap()
}

// Translate xdotool's `alt+shift+1` into holding, pressing and releasing.
fn wtype_args(keys: &str) -> Vec<&str> {
    let mut modifiers: Vec<_> = keys.split('+').collect();
    let key = modifiers.pop().unwrap();
    let hold = modifiers.iter().flat_map(|modifier| ["-M", *modifier]);
    let release = modifiers.iter().flat_map(|modifier| ["-m", *modifier]);
    hold.chain(["-k", key]).chain(release).collect()
}

async fn press_keys<V: gpui::Render + 'static>(
    handle: WindowHandle<V>,
    keys: &[&str],
    cx: &mut AsyncApp,
) {
    let status = if cx.update(|cx| cx.compositor_name() == "Wayland") {
        // A headless seat can have no keyboard until wtype creates one. Its
        // stdin command blocks after uploading the keymap. Close the pipe to
        // send keys only once the compositor has focused our window.
        let mut keyboard = Command::new("wtype")
            .arg("-")
            .args(keys.iter().flat_map(|key| wtype_args(key)))
            .stdin(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (send, focused) = futures::channel::oneshot::channel();
        let subscription = handle
            .update(cx, |_, window, cx| {
                if window.is_window_active() {
                    return None;
                }
                let mut send = Some(send);
                Some(cx.observe_window_activation(window, move |_, window, _| {
                    if window.is_window_active()
                        && let Some(send) = send.take()
                    {
                        let _ = send.send(());
                    }
                }))
            })
            .unwrap();
        if let Some(_subscription) = subscription {
            focused.await.unwrap();
        }
        drop(keyboard.stdin.take());
        keyboard.status().await
    } else {
        Command::new("xdotool")
            .args(["windowfocus", &x11_window(handle, cx), "key"])
            .args(keys)
            .status()
            .await
    };
    assert!(status.unwrap().success());
}

fn check_selection(cx: &AsyncApp) {
    cx.update(|cx| {
        let text = "héllo\n世界 🦀";
        for item in [
            ClipboardItem::new_string_with_json_metadata(text.into(), vec![3, 4]),
            // Same text, so a stale metadata hash would still match.
            ClipboardItem::new_string(text.into()),
            ClipboardItem::new_string(String::new()),
            ClipboardItem::new_string("replacement".into()),
        ] {
            cx.write_to_clipboard(item.clone());
            assert_eq!(cx.read_from_clipboard(), Some(item));
        }

        let image = Image::from_bytes(ImageFormat::PNG, PNG.to_vec());
        cx.write_to_clipboard(ClipboardItem::new_string("before".into()));
        cx.write_to_clipboard(ClipboardItem::new_image(&image));
        let result = cx.read_from_clipboard().expect("missing clipboard image");
        let [gpui::ClipboardEntry::Image(actual)] = result.entries() else {
            panic!("expected only an image");
        };
        assert_eq!(actual.format, image.format);
        assert!(actual.bytes().starts_with(image.bytes()));
        let after = ClipboardItem::new_string("after".into());
        cx.write_to_clipboard(after.clone());
        assert_eq!(cx.read_from_clipboard(), Some(after));

        let paths = ["/one file.txt", "/資料/two.txt"];
        let item = ClipboardItem {
            entries: vec![
                gpui::ClipboardEntry::ExternalPaths(gpui::ExternalPaths(
                    paths.iter().map(std::path::PathBuf::from).collect(),
                )),
                paths.join("\n").into(),
            ],
        };
        cx.write_to_clipboard(item.clone());
        assert_eq!(cx.read_from_clipboard(), Some(item));
    });
}
