use crate::{Action, App, DispatchPhase, Window};
use gpui_util::ResultExt;
use itertools::Either;
use std::any::TypeId;

impl App {
    /// Register a global handler at the end of the bubble phase. Handlers run newest first.
    /// With a window, each handler must call [`App::propagate`] to reach the next handler.
    /// Without a window, handlers continue until one calls [`App::stop_propagation`].
    pub fn on_action<A: Action>(
        &mut self,
        listener: impl Fn(&A, &mut Self) + 'static,
    ) -> &mut Self {
        self.global_action_listeners
            .entry(TypeId::of::<A>())
            .or_default()
            .push(Box::new(move |action, phase, cx| {
                if phase.bubble() {
                    listener(action.downcast_ref().unwrap(), cx);
                }
            }));
        self
    }

    /// Checks if the given action is bound in the current context, as defined by the app's current focus,
    /// the bindings in the element tree, and any global action listeners.
    pub fn is_action_available(&mut self, action: &dyn Action) -> bool {
        if let Some(window) = self.active_window()
            && let Ok(available) =
                window.update(self, |_, window, cx| window.is_action_available(action, cx))
        {
            return available;
        }

        self.has_global_action_listener(action)
    }

    pub(crate) fn has_global_action_listener(&self, action: &dyn Action) -> bool {
        self.global_action_listeners
            .get(&action.type_id())
            .is_some_and(|listeners| !listeners.is_empty())
    }

    pub(crate) fn include_global_actions(&self, actions: &mut Vec<Box<dyn Action>>) {
        for (action_type, listeners) in &self.global_action_listeners {
            if listeners.is_empty() {
                continue;
            }
            if let Err(ix) = actions.binary_search_by_key(action_type, |a| a.type_id())
                && let Ok(action) = self.actions.build_action_type(action_type)
            {
                actions.insert(ix, action);
            }
        }
    }

    /// Dispatch an action to the currently active window or global action handlers.
    /// See [`crate::Action`] for more information on how actions work.
    pub fn dispatch_action(&mut self, action: &dyn Action) {
        if let Some(active_window) = self.active_window() {
            let action = action.boxed_clone();
            let dispatch = move |cx: &mut App| {
                if !cx.windows.contains_key(active_window.window_id()) {
                    cx.dispatch_action(action.as_ref());
                    return;
                }
                active_window
                    .update(cx, |_, window, cx| window.dispatch_action(action, cx))
                    .log_err();
            };
            // A window is taken out of `windows` while it is updated, as in its event listeners.
            if self
                .windows
                .get(active_window.window_id())
                .is_some_and(Option::is_none)
            {
                self.defer(dispatch);
            } else {
                dispatch(self);
            }
            return;
        }

        // Without a window, dispatch runs synchronously inside the caller's handler.
        let was_propagating = std::mem::replace(&mut self.propagate_event, true);
        self.dispatch_global_action_phase(action, DispatchPhase::Capture, None);
        if self.is_propagating() {
            self.dispatch_global_action_phase(action, DispatchPhase::Bubble, None);
        }
        self.propagate_event = was_propagating;
    }

    pub(crate) fn dispatch_global_action_phase(
        &mut self,
        action: &dyn Action,
        phase: DispatchPhase,
        mut window: Option<&mut Window>,
    ) {
        let action_type = action.type_id();
        let Some(listeners_in_map) = self.global_action_listeners.get_mut(&action_type) else {
            return;
        };
        let listeners = std::mem::take(listeners_in_map);
        let ordered = match phase {
            DispatchPhase::Capture => Either::Left(listeners.iter()),
            DispatchPhase::Bubble => Either::Right(listeners.iter().rev()),
        };
        for listener in ordered {
            match window.as_deref_mut() {
                Some(window) => {
                    window.invoke_action_handler(action, phase, self, |action, phase, _, cx| {
                        listener(action, phase, cx);
                    })
                }
                None => listener(action.as_any(), phase, self),
            }
            if !self.is_propagating() {
                break;
            }
        }

        let listeners_in_map = self.global_action_listeners.get_mut(&action_type).unwrap();
        let registered_during_dispatch = std::mem::replace(listeners_in_map, listeners);
        listeners_in_map.extend(registered_during_dispatch);
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        self as gpui, App, Context, FocusHandle, InteractiveElement as _, IntoElement, Modifiers,
        MouseButton, ParentElement as _, Render, Styled as _, TestAppContext, Window, div, point,
        px,
    };
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };

    actions!(app_actions_test, [Ping, Pong]);

    #[gpui::test]
    fn nested_global_action_cannot_resume_a_stopped_action(cx: &mut App) {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let earlier = calls.clone();
        cx.on_action(move |_: &Ping, _| earlier.borrow_mut().push("ping"));
        cx.on_action(|_: &Ping, cx| {
            cx.stop_propagation();
            cx.dispatch_action(&Pong);
        });
        let nested = calls.clone();
        cx.on_action(move |_: &Pong, cx| {
            nested.borrow_mut().push("pong");
            cx.propagate();
        });

        cx.dispatch_action(&Ping);
        assert_eq!(calls.take(), ["pong"]);
    }

    #[gpui::test]
    fn nested_global_action_cannot_stop_its_caller(cx: &mut App) {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let earlier = calls.clone();
        cx.on_action(move |_: &Ping, _| earlier.borrow_mut().push("ping"));
        cx.on_action(|_: &Ping, cx| cx.dispatch_action(&Pong));
        let nested = calls.clone();
        cx.on_action(move |_: &Pong, cx| {
            nested.borrow_mut().push("pong");
            cx.stop_propagation();
        });

        cx.dispatch_action(&Ping);
        assert_eq!(calls.take(), ["pong", "ping"]);
    }

    #[gpui::test]
    fn dispatch_action_reaches_global_listeners_when_the_active_window_closes(
        cx: &mut TestAppContext,
    ) {
        let pings = Rc::new(Cell::new(0));
        cx.update(|cx| {
            let pings = pings.clone();
            cx.on_action(move |_: &Ping, _| pings.set(pings.get() + 1));
        });
        let _other_window = cx.add_window(|_, _| gpui::Empty);

        let window = cx.add_window(|_, _| gpui::Empty);
        window
            .update(cx, |_, window, cx| {
                window.activate_window();
                window.remove_window();
                cx.dispatch_action(&Ping);
            })
            .unwrap();
        assert_eq!(pings.get(), 1);

        let window = cx.add_window(|_, _| gpui::Empty);
        let _subscription = cx.read(|cx| cx.on_window_closed(|cx, _| cx.dispatch_action(&Ping)));
        window
            .update(cx, |_, window, _| {
                window.activate_window();
                window.remove_window();
            })
            .unwrap();
        assert_eq!(pings.get(), 2);
    }

    #[gpui::test]
    fn dispatch_action_from_a_window_listener_reaches_the_window(cx: &mut TestAppContext) {
        struct View {
            focus_handle: FocusHandle,
            pings: Rc<Cell<usize>>,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let pings = self.pings.clone();
                div()
                    .track_focus(&self.focus_handle)
                    .size_full()
                    .on_action(move |_: &Ping, _, _| pings.set(pings.get() + 1))
                    .child(
                        div()
                            .size(px(50.))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.dispatch_action(&Ping)),
                    )
            }
        }

        let pings = Rc::new(Cell::new(0));
        let (_, cx) = cx.add_window_view(|window, cx| {
            let focus_handle = cx.focus_handle();
            window.focus(&focus_handle, cx);
            View {
                focus_handle,
                pings: pings.clone(),
            }
        });
        cx.update(|window, _| window.activate_window());

        cx.simulate_mouse_down(
            point(px(10.), px(10.)),
            MouseButton::Left,
            Modifiers::none(),
        );

        assert_eq!(pings.get(), 1);
    }

    #[gpui::test]
    fn global_listener_registration_during_dispatch_preserves_state(cx: &mut TestAppContext) {
        let calls = Rc::new(Cell::new(0));
        let available_during_dispatch = Rc::new(Cell::new(true));

        cx.update(|app| {
            app.on_action({
                let calls = calls.clone();
                let available_during_dispatch = available_during_dispatch.clone();
                move |_: &Ping, app| {
                    let call = calls.get() + 1;
                    calls.set(call);
                    if call == 1 {
                        available_during_dispatch.set(app.is_action_available(&Ping));
                        let calls = calls.clone();
                        app.on_action(move |_: &Ping, _| calls.set(calls.get() + 1));
                    }
                }
            });

            app.dispatch_action(&Ping);
            assert_eq!(calls.get(), 1);
            app.dispatch_action(&Ping);
            assert_eq!(calls.get(), 3);
        });

        assert!(!available_during_dispatch.get());
    }
}
