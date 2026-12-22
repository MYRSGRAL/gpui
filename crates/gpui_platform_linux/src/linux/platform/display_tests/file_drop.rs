//! Drop files on a window from a second X11 client that speaks XDND.
use super::{open_window, x11_window};
use async_process::Command;
use futures::{StreamExt, channel::mpsc};
use gpui::{AsyncApp, ExternalPaths, Window, div, point, prelude::*, px};
use std::path::PathBuf;
use x11rb::{
    connection::Connection as _,
    protocol::{
        Event,
        xproto::{
            ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _, CreateWindowAux,
            EventMask, PropMode, Property, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent,
            SelectionRequestEvent, WindowClass,
        },
    },
    wrapper::ConnectionExt as _,
};

struct DropTarget(mpsc::UnboundedSender<Vec<PathBuf>>);

impl Render for DropTarget {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, _| {
                let _ = this.0.unbounded_send(paths.paths().to_vec());
            }))
    }
}

pub(super) async fn check(cx: &mut AsyncApp) {
    let (drops, mut dropped) = mpsc::unbounded();
    let handle = open_window(cx, point(px(40.), px(40.)), move |_| DropTarget(drops)).await;
    let id = x11_window(handle, cx);
    // GPUI takes the drop position from the pointer.
    let status = Command::new("xdotool")
        .args(["mousemove", "--window", &id, "32", "32"])
        .status()
        .await
        .unwrap();
    assert!(status.success());

    // The URI list is longer than 4096 bytes.
    let paths: Vec<PathBuf> = (0..200)
        .map(|index| format!("/tmp/dropped/ё-file-{index:03}").into())
        .collect();
    let uri_list: String = paths
        .iter()
        .map(|path| format!("file://{}\r\n", path.display()))
        .collect();
    let target = id.parse().unwrap();
    let task = cx.background_executor().spawn(async move {
        for transfer in [
            Transfer::Direct,
            Transfer::Incremental,
            Transfer::Restart,
            Transfer::Stalled,
        ] {
            drag_and_drop(target, uri_list.as_bytes(), transfer);
        }
    });
    task.await;
    for _ in 0..3 {
        assert_eq!(dropped.next().await.as_ref(), Some(&paths));
    }
    assert!(matches!(dropped.try_recv(), Err(err) if err.is_empty()));
    handle
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
}

#[derive(Clone, Copy)]
enum Transfer {
    Direct,
    Incremental,
    Restart,
    Stalled,
}

fn drag_and_drop(target: u32, uri_list: &[u8], transfer: Transfer) {
    let (connection, screen) = x11rb::connect(None).unwrap();
    let atom = |name: &str| {
        connection
            .intern_atom(false, name.as_bytes())
            .unwrap()
            .reply()
            .unwrap()
            .atom
    };
    let source = connection.generate_id().unwrap();
    connection
        .create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            source,
            connection.setup().roots[screen].root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        )
        .unwrap();
    connection
        .set_selection_owner(source, atom("XdndSelection"), x11rb::CURRENT_TIME)
        .unwrap();

    let send = |name: &str, data: [u32; 5]| {
        let message = ClientMessageEvent::new(32, target, atom(name), data);
        connection
            .send_event(false, target, EventMask::NO_EVENT, message)
            .unwrap();
        connection.flush().unwrap();
    };
    let enter = || {
        send("XdndEnter", [source, 5 << 24, atom("text/uri-list"), 0, 0]);
        send("XdndPosition", [source, 0, 0, 0, atom("XdndActionCopy")]);
    };
    enter();

    let write = |request: SelectionRequestEvent, data: &[u8]| {
        connection
            .change_property8(
                PropMode::REPLACE,
                request.requestor,
                request.property,
                request.target,
                data,
            )
            .unwrap();
        connection.flush().unwrap();
    };

    let finished = atom("XdndFinished");
    // Граница первого чанка проходит внутри символа UTF-8.
    let split = b"file:///tmp/dropped/".len() + 1;
    let mut chunks = std::iter::once(&uri_list[..split])
        .chain(uri_list[split..].chunks(1024))
        .chain(std::iter::once(&[][..]));
    let mut request = None;
    let mut canceled: Option<SelectionRequestEvent> = None;
    let mut sent_canceled_chunk = false;
    let mut deleted_terminator = false;
    loop {
        match connection.wait_for_event().unwrap() {
            Event::SelectionRequest(event) => {
                assert!(request.replace(event).is_none());
                if let Some(old) = canceled {
                    assert_ne!(
                        (old.requestor, old.property),
                        (event.requestor, event.property)
                    );
                    write(old, b"file:///tmp/late-chunk\r\n");
                }
                match transfer {
                    Transfer::Direct => write(event, uri_list),
                    Transfer::Incremental | Transfer::Restart | Transfer::Stalled => {
                        connection
                            .change_window_attributes(
                                event.requestor,
                                &ChangeWindowAttributesAux::new()
                                    .event_mask(EventMask::PROPERTY_CHANGE),
                            )
                            .unwrap();
                        connection
                            .change_property32(
                                PropMode::REPLACE,
                                event.requestor,
                                event.property,
                                atom("INCR"),
                                &[uri_list.len().try_into().unwrap()],
                            )
                            .unwrap();
                    }
                }
                let notify = SelectionNotifyEvent {
                    response_type: SELECTION_NOTIFY_EVENT,
                    sequence: 0,
                    time: event.time,
                    requestor: event.requestor,
                    selection: event.selection,
                    target: event.target,
                    property: event.property,
                };
                connection
                    .send_event(false, event.requestor, EventMask::NO_EVENT, notify)
                    .unwrap();
                connection.flush().unwrap();
                if !matches!(transfer, Transfer::Restart) || canceled.is_some() {
                    send("XdndDrop", [source, 0, 0, 0, 0]);
                }
            }
            Event::PropertyNotify(event) if event.state == Property::DELETE => {
                let Some(active) = request else { continue };
                if event.window != active.requestor || event.atom != active.property {
                    continue;
                }
                if matches!(transfer, Transfer::Stalled) {
                    continue;
                }
                if matches!(transfer, Transfer::Restart) && canceled.is_none() {
                    if sent_canceled_chunk {
                        send("XdndLeave", [source, 0, 0, 0, 0]);
                        canceled = request.take();
                        enter();
                    } else {
                        write(active, b"file:///tmp/canceled-chunk\r\n");
                        sent_canceled_chunk = true;
                    }
                } else if let Some(chunk) = chunks.next() {
                    write(active, chunk);
                } else {
                    deleted_terminator = true;
                }
            }
            Event::ClientMessage(message) if message.type_ == finished => {
                if matches!(transfer, Transfer::Incremental | Transfer::Restart) {
                    assert!(
                        deleted_terminator,
                        "drop finished before all INCR data was received"
                    );
                }
                assert_eq!(
                    message.data.as_data32()[1],
                    u32::from(!matches!(transfer, Transfer::Stalled)),
                    "неверный результат переноса",
                );
                break;
            }
            _ => {}
        }
    }
}
