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
        [
            Transfer::Direct,
            Transfer::Incremental,
            Transfer::Restart,
            Transfer::Stalled,
            Transfer::Late,
            Transfer::Empty,
            Transfer::Invalid,
        ]
        .map(|transfer| drag_and_drop(target, uri_list.as_bytes(), transfer))
    });
    assert_eq!(task.await, [true, true, true, false, true, false, false]);
    for _ in 0..4 {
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
    Late,
    Empty,
    Invalid,
}

fn drag_and_drop(target: u32, uri_list: &[u8], transfer: Transfer) -> bool {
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
    let uri_list = match transfer {
        Transfer::Empty => &[][..],
        Transfer::Invalid => b"https://example.invalid/non-file\r\n",
        Transfer::Direct
        | Transfer::Incremental
        | Transfer::Restart
        | Transfer::Stalled
        | Transfer::Late => uri_list,
    };
    // Граница первого чанка проходит внутри символа UTF-8.
    let split = (b"file:///tmp/dropped/".len() + 1).min(uri_list.len());
    let mut chunks = std::iter::once(&uri_list[..split])
        .chain(uri_list[split..].chunks(1024))
        .filter(|chunk| !chunk.is_empty())
        .chain(std::iter::once(&[][..]));
    let mut request = None;
    let mut canceled: Option<SelectionRequestEvent> = None;
    let mut sent_canceled_chunk = false;
    let mut deleted_terminator = false;
    let mut last_delete_time = x11rb::CURRENT_TIME;
    loop {
        match connection.wait_for_event().unwrap() {
            Event::SelectionRequest(event) => {
                assert!(request.replace(event).is_none());
                if let Some(old) = canceled {
                    assert_ne!(
                        (old.requestor, old.property),
                        (event.requestor, event.property)
                    );
                    if matches!(transfer, Transfer::Restart) {
                        write(old, b"file:///tmp/late-chunk\r\n");
                    }
                }
                if matches!(transfer, Transfer::Direct)
                    || matches!(transfer, Transfer::Late) && canceled.is_some()
                {
                    write(event, uri_list);
                } else {
                    connection
                        .change_window_attributes(
                            event.requestor,
                            &ChangeWindowAttributesAux::new().event_mask(
                                EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY,
                            ),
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
                if !matches!(transfer, Transfer::Restart | Transfer::Late)
                    || matches!(transfer, Transfer::Restart) && canceled.is_some()
                {
                    send("XdndDrop", [source, 0, 0, 0, 0]);
                }
            }
            Event::PropertyNotify(event) if event.state == Property::DELETE => {
                let Some(active) = request else { continue };
                if event.window != active.requestor || event.atom != active.property {
                    continue;
                }
                last_delete_time = event.time;
                if matches!(transfer, Transfer::Stalled | Transfer::Late) {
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
            Event::DestroyNotify(event)
                if matches!(transfer, Transfer::Late)
                    && canceled.is_none()
                    && request.is_some_and(|request| request.requestor == event.window) =>
            {
                // После сценария Restart запросы используют дочернее окно. Его закрытие
                // подтверждает, что получатель уже прекратил ждать первый ответ.
                canceled = request.take();
                send("XdndDrop", [source, 0, last_delete_time, 0, 0]);
            }
            Event::ClientMessage(message) if message.type_ == finished => {
                if matches!(
                    transfer,
                    Transfer::Incremental | Transfer::Restart | Transfer::Empty | Transfer::Invalid
                ) {
                    assert!(
                        deleted_terminator,
                        "drop finished before all INCR data was received"
                    );
                }
                return message.data.as_data32()[1] != 0;
            }
            _ => {}
        }
    }
}
