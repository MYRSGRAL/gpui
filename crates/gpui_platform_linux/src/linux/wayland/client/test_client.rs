use std::{
    cell::{Ref, RefCell},
    io::{self, Read as _, Write as _},
    os::unix::net::UnixStream,
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};

use calloop::EventLoop;
use gpui::{GraphicalEnvironment, WindowKind};
use wayland_client::{
    Connection, Dispatch, Proxy, WEnum,
    protocol::{wl_keyboard, wl_seat},
};

use super::{WaylandClientState, WaylandClientStatePtr, WaylandConnection, WaylandWindow};
use crate::linux::LinuxCommon;

/// A client of a compositor that announces its globals and then stays silent.
/// The test plays the compositor's events, without a display server or a GPU.
pub(in crate::linux::wayland) struct TestClient {
    pub(super) wayland: WaylandConnection,
    event_loop: EventLoop<'static, ()>,
    compositor: UnixStream,
    requests: Arc<Mutex<Vec<Request>>>,
}

/// What the client asked the compositor for. The arguments are words of the message, so a string
/// takes several of them.
struct Request {
    object: u32,
    opcode: u16,
    arguments: Vec<u32>,
}

/// What the compositor tells about its globals. The name of a global is a number.
#[derive(Clone, Copy, Debug)]
pub(super) enum RegistryEvent {
    Global(u32, &'static str, u32),
    GlobalRemove(u32),
}

pub(super) const FIRST_SEAT: u32 = 3;

const GLOBALS: [RegistryEvent; 5] = [
    RegistryEvent::Global(1, "wl_compositor", 6),
    RegistryEvent::Global(2, "wl_shm", 1),
    RegistryEvent::Global(FIRST_SEAT, "wl_seat", 7),
    RegistryEvent::Global(4, "wl_output", 4),
    RegistryEvent::Global(5, "xdg_wm_base", 6),
];

impl TestClient {
    pub(in crate::linux::wayland) fn connect() -> Self {
        Self::connect_with(&[], &[])
    }

    /// Connects to a compositor that announces more globals `at_start`, and sends the events in
    /// `later` once the client has bound the globals.
    pub(super) fn connect_with(
        at_start: &'static [RegistryEvent],
        later: &'static [RegistryEvent],
    ) -> Self {
        Self::connect_inner(at_start, later, false)
    }

    pub(super) fn connect_with_foreground_executor(at_start: &'static [RegistryEvent]) -> Self {
        Self::connect_inner(at_start, &[], true)
    }

    fn connect_inner(
        at_start: &'static [RegistryEvent],
        later: &'static [RegistryEvent],
        foreground_executor: bool,
    ) -> Self {
        let event_loop = EventLoop::try_new().expect("event loop");
        let (common, main_receiver, power_receiver) = LinuxCommon::new(event_loop.get_signal());
        let common = Rc::new(RefCell::new(common));
        if foreground_executor {
            LinuxCommon::register_sources(
                &common,
                &event_loop.handle(),
                main_receiver,
                power_receiver,
            )
            .expect("источники событий Linux");
        }
        let (client, server) = UnixStream::pair().expect("socket pair");
        let compositor = server.try_clone().expect("the compositor's socket");
        let requests = Arc::new(Mutex::new(Vec::new()));
        std::thread::spawn({
            let requests = requests.clone();
            move || announce_globals(server, at_start, later, &requests)
        });
        let wayland = WaylandConnection::attach(
            event_loop.handle(),
            common,
            &GraphicalEnvironment::default(),
            Some(client),
            None,
        )
        .expect("connection");
        Self {
            wayland,
            event_loop,
            compositor,
            requests,
        }
    }

    /// Runs what is due on the event loop, like a write to a pipe.
    pub(super) fn dispatch(&mut self) {
        self.event_loop
            .dispatch(Duration::ZERO, &mut ())
            .expect("event loop");
    }

    /// Opens a window that is never drawn. It must be dropped before the client.
    pub(in crate::linux::wayland) fn open_window(&self) -> WaylandWindow {
        self.open_window_of_kind(WindowKind::Normal, None)
    }

    /// Like `open_window`, for example for a popup, which needs a parent.
    pub(super) fn open_window_of_kind(
        &self,
        kind: WindowKind,
        parent: Option<&WaylandWindow>,
    ) -> WaylandWindow {
        let parent = parent.map(|parent| parent.0.clone());
        let pointer = WaylandClientStatePtr(Rc::downgrade(&self.wayland.0));
        let mut state = self.wayland.0.borrow_mut();
        let id = state.windows.len() as u64 + 1;
        let window =
            WaylandWindow::without_renderer(id, state.globals.clone(), pointer, kind, parent);
        let surface_id = window.0.surface().id();
        state.windows.insert(surface_id, window.0.clone());
        window
    }

    pub(super) fn state(&self) -> Ref<'_, WaylandClientState> {
        self.wayland.0.borrow()
    }

    pub(super) fn enable_keyboard(&self) -> wl_keyboard::WlKeyboard {
        let seat = self.state().wl_seat.clone();
        self.send(
            &seat,
            wl_seat::Event::Capabilities {
                capabilities: WEnum::Value(wl_seat::Capability::Keyboard),
            },
        );
        self.state().wl_keyboard.clone().expect("клавиатура")
    }

    pub(super) fn connection(&self) -> Connection {
        let backend = self.state().wl_seat.backend().upgrade();
        Connection::from_backend(backend.expect("backend"))
    }

    pub(super) fn send<P>(&self, proxy: &P, event: P::Event)
    where
        P: Proxy + 'static,
        WaylandClientStatePtr: Dispatch<P, ()>,
    {
        self.send_with_data(proxy, event, &());
    }

    /// Like `send`, for an object that was created with `data`.
    pub(super) fn send_with_data<P, D>(&self, proxy: &P, event: P::Event, data: &D)
    where
        P: Proxy + 'static,
        WaylandClientStatePtr: Dispatch<P, D>,
    {
        let queue = self.state().globals.qh.clone();
        let mut client = WaylandClientStatePtr(Rc::downgrade(&self.wayland.0));
        <WaylandClientStatePtr as Dispatch<P, D>>::event(
            &mut client,
            proxy,
            event,
            data,
            &self.connection(),
            &queue,
        );
    }

    /// Sends an event over the connection and lets the client handle it.
    pub(super) fn emit(&mut self, object: u32, opcode: u16, arguments: &[u32]) {
        let arguments = arguments
            .iter()
            .flat_map(|argument| argument.to_ne_bytes())
            .collect::<Vec<_>>();
        send_event(&mut self.compositor, object, opcode.into(), &arguments).expect("event");
        self.dispatch();
    }

    /// The arguments of the last such request that the compositor received.
    pub(super) fn last_request(&self, object: u32, opcode: u16) -> Option<Vec<u32>> {
        self.connection().roundtrip().expect("round trip");
        let requests = self.requests.lock().expect("requests");
        let request = requests
            .iter()
            .rfind(|request| (request.object, request.opcode) == (object, opcode))?;
        Some(request.arguments.clone())
    }
}

/// Answers `wl_display.get_registry` and `wl_display.sync` until the client disconnects.
fn announce_globals(
    mut socket: UnixStream,
    at_start: &[RegistryEvent],
    later: &[RegistryEvent],
    requests: &Mutex<Vec<Request>>,
) -> io::Result<()> {
    const DISPLAY: u32 = 1;
    const SYNC: u32 = 0;
    const GET_REGISTRY: u32 = 1;

    let mut registry = 0;
    let mut syncs = 0;
    loop {
        let object = read_word(&mut socket)?;
        let size_and_opcode = read_word(&mut socket)?;
        let mut arguments = vec![0; (size_and_opcode >> 16) as usize - 8];
        socket.read_exact(&mut arguments)?;
        requests.lock().expect("requests").push(Request {
            object,
            opcode: size_and_opcode as u16,
            arguments: arguments
                .chunks_exact(4)
                .map(|word| u32::from_ne_bytes([word[0], word[1], word[2], word[3]]))
                .collect(),
        });
        if object != DISPLAY {
            continue;
        }
        let new_object =
            u32::from_ne_bytes([arguments[0], arguments[1], arguments[2], arguments[3]]);
        match size_and_opcode & 0xffff {
            SYNC => {
                // The client syncs first to receive the globals, and again after it bound them.
                syncs += 1;
                if syncs == 2 {
                    send_registry_events(&mut socket, registry, later)?;
                }
                send_event(&mut socket, new_object, 0, &0u32.to_ne_bytes())?;
            }
            GET_REGISTRY => {
                registry = new_object;
                send_registry_events(&mut socket, registry, &GLOBALS)?;
                send_registry_events(&mut socket, registry, at_start)?;
            }
            _ => {}
        }
    }
}

fn send_registry_events(
    socket: &mut UnixStream,
    registry: u32,
    events: &[RegistryEvent],
) -> io::Result<()> {
    for event in events {
        match *event {
            RegistryEvent::Global(name, interface, version) => {
                let mut global = name.to_ne_bytes().to_vec();
                global.extend((interface.len() as u32 + 1).to_ne_bytes());
                global.extend(interface.as_bytes());
                // The terminating NUL, then padding to a whole word.
                global.push(0);
                global.resize(global.len().next_multiple_of(4), 0);
                global.extend(version.to_ne_bytes());
                send_event(socket, registry, 0, &global)?;
            }
            RegistryEvent::GlobalRemove(name) => {
                send_event(socket, registry, 1, &name.to_ne_bytes())?;
            }
        }
    }
    Ok(())
}

fn read_word(socket: &mut UnixStream) -> io::Result<u32> {
    let mut word = [0; 4];
    socket.read_exact(&mut word)?;
    Ok(u32::from_ne_bytes(word))
}

fn send_event(
    socket: &mut UnixStream,
    object: u32,
    opcode: u32,
    arguments: &[u8],
) -> io::Result<()> {
    let mut message = object.to_ne_bytes().to_vec();
    message.extend((((arguments.len() as u32 + 8) << 16) | opcode).to_ne_bytes());
    message.extend(arguments);
    socket.write_all(&message)
}
