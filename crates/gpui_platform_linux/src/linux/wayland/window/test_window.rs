use gpui::{Empty, WindowHandle, WindowId};

use super::*;
use crate::linux::wayland::client::test_client::TestClient;

impl WaylandWindow {
    /// A window that is never drawn, because a test has no GPU.
    pub(in crate::linux::wayland) fn without_renderer(
        id: u64,
        globals: Globals,
        client: WaylandClientStatePtr,
        kind: WindowKind,
        parent: Option<WaylandWindowStatePtr>,
    ) -> Self {
        let bounds = Bounds::new(Point::default(), size(px(800.), px(600.)));
        let params = WindowParams {
            window_bounds: WindowBounds::Windowed(bounds),
            titlebar: None,
            kind,
            is_movable: true,
            app_owns_titlebar_drag: false,
            is_resizable: true,
            is_minimizable: true,
            focus: true,
            show: true,
            icon: None,
            display_id: None,
            app_id: None,
            window_min_size: None,
        };
        let surface = globals.compositor.create_surface(&globals.qh, ());
        let surface_state =
            WaylandSurfaceState::new(&surface, &globals, &params, parent.clone(), None, None)
                .unwrap();
        let frame_ping = globals.frame_ping.clone();
        let state = WaylandWindowState {
            surface_state,
            parent,
            children: FxHashMap::default(),
            surface,
            title: String::new(),
            app_id: None,
            appearance: WindowAppearance::Light,
            kde_blur: None,
            background_effects: None,
            viewport: None,
            fractional_scale: None,
            outputs: FxHashMap::default(),
            display: None,
            globals,
            renderer: None,
            bounds,
            pending_client_resize: None,
            scale: 1.0,
            input_handler: None,
            ime_focus: None,
            decorations: WindowDecorations::Client,
            background_appearance: WindowBackgroundAppearance::Opaque,
            fullscreen: false,
            maximized: false,
            visibility: WindowVisibility::Visible,
            tiling: Tiling::default(),
            window_bounds: bounds,
            client,
            handle: WindowHandle::<Empty>::new(WindowId::from(id)).into(),
            active: false,
            hovered: false,
            redraw_requested: false,
            presentation: PresentationState::Unpresented,
            pending_frame_callback: None,
            in_progress_configure: None,
            resize_throttle: false,
            in_progress_window_controls: None,
            window_controls: WindowControls::default(),
            client_inset: None,
            client_corner_radii: Corners::default(),
            accesskit_adapter: None,
        };
        Self(WaylandWindowStatePtr {
            state: Rc::new(RefCell::new(state)),
            callbacks: Rc::new(RefCell::new(Callbacks::default())),
            frame_loop: Rc::new(Cell::new(FrameLoop::Unconfigured)),
            frame_ping,
        })
    }
}

#[test]
fn request_frame_callback_can_register_window_callbacks() {
    let client = TestClient::connect();
    let window = Rc::new(client.open_window());
    let frames = Rc::new(Cell::new(0));
    let replacement_frames = Rc::new(Cell::new(0));

    window.on_request_frame(Box::new({
        let window = Rc::downgrade(&window);
        let frames = frames.clone();
        let replacement_frames = replacement_frames.clone();
        move |_| {
            let count = frames.get() + 1;
            frames.set(count);
            let window = window.upgrade().expect("window is alive");
            window.on_should_close(Box::new(|| false));
            if count == 2 {
                let replacement_frames = replacement_frames.clone();
                window.on_request_frame(Box::new(move |_| {
                    replacement_frames.set(replacement_frames.get() + 1);
                }));
            }
        }
    }));

    window.0.frame(None, FrameRequestSource::NativeCallback);
    assert_eq!(frames.get(), 1);
    assert!(!window.0.handle_toplevel_event(xdg_toplevel::Event::Close));

    window.0.frame(None, FrameRequestSource::NativeCallback);
    assert_eq!(frames.get(), 2);

    window.0.frame(None, FrameRequestSource::NativeCallback);
    assert_eq!(frames.get(), 2);
    assert_eq!(replacement_frames.get(), 1);
}

#[test]
fn window_controls_appearance_callback_can_register_window_callbacks() {
    let client = TestClient::connect();
    let window = Rc::new(client.open_window());
    let calls = Rc::new(Cell::new(0));
    let replacement_calls = Rc::new(Cell::new(0));

    window.on_appearance_changed(Box::new({
        let window = Rc::downgrade(&window);
        let calls = calls.clone();
        let replacement_calls = replacement_calls.clone();
        move || {
            let count = calls.get() + 1;
            calls.set(count);
            let window = window.upgrade().expect("window is alive");
            window.on_should_close(Box::new(|| false));
            if count == 2 {
                let replacement_calls = replacement_calls.clone();
                window.on_appearance_changed(Box::new(move || {
                    replacement_calls.set(replacement_calls.get() + 1);
                }));
            }
        }
    }));

    let maximize = (xdg_toplevel::WmCapabilities::Maximize as u32)
        .to_ne_bytes()
        .to_vec();
    for serial in 1..=3 {
        window
            .0
            .handle_toplevel_event(xdg_toplevel::Event::WmCapabilities {
                capabilities: maximize.clone(),
            });
        window
            .0
            .handle_xdg_surface_event(xdg_surface::Event::Configure { serial });
    }

    assert!(window.window_controls().maximize);
    assert_eq!(calls.get(), 2);
    assert_eq!(replacement_calls.get(), 1);
    assert!(!window.0.handle_toplevel_event(xdg_toplevel::Event::Close));
}

#[test]
fn should_close_callback_can_reregister_itself() {
    let client = TestClient::connect();
    let window = Rc::new(client.open_window());
    let first_calls = Rc::new(Cell::new(0));
    let second_calls = Rc::new(Cell::new(0));
    let closed = Rc::new(Cell::new(false));

    window.on_close(Box::new({
        let closed = closed.clone();
        move || closed.set(true)
    }));
    window.on_should_close(Box::new({
        let window = Rc::downgrade(&window);
        let first_calls = first_calls.clone();
        let second_calls = second_calls.clone();
        move || {
            let count = first_calls.get() + 1;
            first_calls.set(count);
            if count == 2 {
                let window = window.upgrade().expect("window is alive");
                let second_calls = second_calls.clone();
                window.on_should_close(Box::new(move || {
                    second_calls.set(second_calls.get() + 1);
                    true
                }));
            }
            false
        }
    }));

    assert!(!window.0.handle_toplevel_event(xdg_toplevel::Event::Close));
    assert_eq!(first_calls.get(), 1);
    assert!(!closed.get());

    assert!(!window.0.handle_toplevel_event(xdg_toplevel::Event::Close));
    assert_eq!(first_calls.get(), 2);
    assert!(!closed.get());

    assert!(window.0.handle_toplevel_event(xdg_toplevel::Event::Close));
    assert_eq!(first_calls.get(), 2);
    assert_eq!(second_calls.get(), 1);
    assert!(closed.get());
}

#[test]
fn close_callback_can_register_window_callbacks() {
    let client = TestClient::connect();
    let window = Rc::new(client.open_window());
    let close_calls = Rc::new(Cell::new(0));

    window.on_close(Box::new({
        let window = Rc::downgrade(&window);
        let close_calls = close_calls.clone();
        move || {
            close_calls.set(close_calls.get() + 1);
            window
                .upgrade()
                .expect("window is alive")
                .on_should_close(Box::new(|| false));
        }
    }));

    window.0.close();
    window.0.close();

    assert_eq!(close_calls.get(), 1);
    assert!(!window.0.handle_toplevel_event(xdg_toplevel::Event::Close));
}
