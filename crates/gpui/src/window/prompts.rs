use std::{ops::Deref, rc::Rc};

use accesskit::Role;
use futures::channel::oneshot;

use crate::{
    AnyView, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, Modifiers, ParentElement, PromptButton, PromptLevel, Render,
    StatefulInteractiveElement, Styled, Subscription, div, opaque_grey,
    prelude::FluentBuilder as _, text, white,
};

use super::Window;

/// The event emitted when a prompt's option is selected.
/// The usize is the index of the selected option, from the actions
/// passed to the prompt.
pub struct PromptResponse(pub usize);

/// A prompt that can be rendered in the window.
pub trait Prompt: EventEmitter<PromptResponse> + Focusable {}

impl<V: EventEmitter<PromptResponse> + Focusable> Prompt for V {}

/// A handle to a prompt that can be used to interact with it.
pub struct PromptHandle {
    sender: oneshot::Sender<usize>,
}

impl PromptHandle {
    pub(crate) fn new(sender: oneshot::Sender<usize>) -> Self {
        Self { sender }
    }

    /// Construct a new prompt handle from a view of the appropriate types
    pub fn with_view<V: Prompt + Render>(
        self,
        view: Entity<V>,
        window: &mut Window,
        cx: &mut App,
    ) -> RenderablePromptHandle {
        // A prompt that replaces another one returns focus to where the first one found it.
        let previous_focus = match &window.prompt {
            Some(replaced) => replaced.previous_focus.clone(),
            None => window.focused(cx),
        };
        let window_handle = window.window_handle();
        let prompt_view = Rc::new(AnyView::from(view.clone()));
        // Builder может сохранить созданный handle вне окна.
        let response_view = Rc::downgrade(&prompt_view);
        let prompt_focus = view.focus_handle(cx);
        let response_subscription = cx.subscribe(&view, move |_, response: &PromptResponse, cx| {
            let Some(response_view) = response_view.upgrade() else {
                return;
            };
            window_handle
                .update(cx, |_, window, cx| {
                    if let Some(prompt) = window
                        .prompt
                        .take_if(|active| Rc::ptr_eq(&active.view, &response_view))
                    {
                        prompt.sender.send(response.0).ok();
                        // Restoring the focus only redraws if it moves.
                        window.refresh();
                        if let Some(previous_focus) = prompt.previous_focus {
                            window.focus(&previous_focus, cx);
                        } else if prompt_focus.id.contains_focused(window, cx) {
                            window.blur(cx);
                        }
                    }
                })
                .ok();
        });
        window.focus(&prompt_focus, cx);

        RenderablePromptHandle {
            _response_subscription: response_subscription,
            view: prompt_view,
            previous_focus,
            sender: self.sender,
        }
    }
}

/// A prompt handle capable of being rendered in a window.
pub struct RenderablePromptHandle {
    _response_subscription: Subscription,
    pub(super) view: Rc<AnyView>,
    previous_focus: Option<FocusHandle>,
    sender: oneshot::Sender<usize>,
}

/// Use this function in conjunction with [App::set_prompt_builder] to force
/// GPUI to always use the fallback prompt renderer.
pub fn fallback_prompt_renderer(
    level: PromptLevel,
    message: &str,
    detail: Option<&str>,
    actions: &[PromptButton],
    handle: PromptHandle,
    window: &mut Window,
    cx: &mut App,
) -> RenderablePromptHandle {
    let renderer = cx.new(|cx| FallbackPromptRenderer {
        _level: level,
        message: message.to_string(),
        detail: detail.map(ToString::to_string),
        actions: actions.to_vec(),
        focus: cx.focus_handle(),
    });

    handle.with_view(renderer, window, cx)
}

/// The default GPUI fallback for rendering prompts, when the platform doesn't support it.
pub struct FallbackPromptRenderer {
    _level: PromptLevel,
    message: String,
    detail: Option<String>,
    actions: Vec<PromptButton>,
    focus: FocusHandle,
}

impl Render for FallbackPromptRenderer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let prompt = div()
            .id("fallback-prompt")
            .role(Role::AlertDialog)
            .aria_label(self.message.clone())
            .when_some(self.detail.clone(), |prompt, detail| {
                prompt.aria_description(detail)
            })
            .cursor_default()
            .track_focus(&self.focus)
            .on_key_down(|event, window, cx| {
                let key = &event.keystroke;
                if key.key != "tab"
                    || !key.modifiers.is_subset_of(&Modifiers::shift())
                    || window.default_prevented()
                {
                    return;
                }
                if key.modifiers.shift {
                    window.focus_prev(cx);
                } else {
                    window.focus_next(cx);
                }
                cx.stop_propagation();
            })
            .w_72()
            .bg(white())
            .rounded_lg()
            .overflow_hidden()
            .overflow_y_scroll()
            .p_3()
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .justify_around()
                    .child(div().overflow_hidden().child(text!(self.message.clone()))),
            )
            .children(self.detail.clone().map(|detail| {
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .justify_around()
                    .text_sm()
                    .mb_2()
                    .child(div().overflow_hidden().child(text!(detail)))
            }))
            .children(self.actions.iter().enumerate().map(|(ix, action)| {
                div()
                    .flex()
                    .flex_row()
                    .justify_around()
                    .border_1()
                    .border_color(opaque_grey(0.2, 0.5))
                    .mt_1()
                    .rounded_xs()
                    .cursor_pointer()
                    .text_sm()
                    .child(action.label().clone())
                    .id(ix)
                    .role(Role::Button)
                    .aria_label(action.label().clone())
                    .focusable()
                    .tab_stop(true)
                    .focus_visible(|style| {
                        style
                            .border_color(crate::rgb(0x1d4ed8))
                            .bg(crate::rgb(0xdbeafe))
                    })
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(PromptResponse(ix));
                        cx.stop_propagation();
                    }))
            }));

        div()
            .size_full()
            .child(
                div()
                    .size_full()
                    .bg(opaque_grey(0.5, 0.6))
                    .absolute()
                    .top_0()
                    .left_0()
                    .occlude(),
            )
            .child(
                div()
                    .size_full()
                    .absolute()
                    .top_0()
                    .left_0()
                    .flex()
                    .flex_col()
                    .justify_around()
                    .child(
                        // Shrinks to the window, so that a taller prompt scrolls.
                        div()
                            .w_full()
                            .min_h_0()
                            .flex()
                            .flex_row()
                            .justify_around()
                            .child(prompt),
                    ),
            )
    }
}

impl EventEmitter<PromptResponse> for FallbackPromptRenderer {}

impl Focusable for FallbackPromptRenderer {
    fn focus_handle(&self, _: &crate::App) -> FocusHandle {
        self.focus.clone()
    }
}

pub(crate) enum PromptBuilder {
    Default,
    Custom(
        Box<
            dyn Fn(
                PromptLevel,
                &str,
                Option<&str>,
                &[PromptButton],
                PromptHandle,
                &mut Window,
                &mut App,
            ) -> RenderablePromptHandle,
        >,
    ),
}

impl Deref for PromptBuilder {
    type Target = dyn Fn(
        PromptLevel,
        &str,
        Option<&str>,
        &[PromptButton],
        PromptHandle,
        &mut Window,
        &mut App,
    ) -> RenderablePromptHandle;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Default => &fallback_prompt_renderer,
            Self::Custom(f) => f.as_ref(),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        App, AppContext as _, Context, Empty, EventEmitter, FocusHandle, Focusable,
        InteractiveElement as _, IntoElement, Modifiers, ParentElement as _, PromptLevel,
        PromptResponse, Render, ScrollDelta, ScrollEvent, StatefulInteractiveElement as _,
        Styled as _, TestAppContext, Window, div, fallback_prompt_renderer, opaque_grey, point, px,
        white,
    };
    use accesskit::Role;
    use std::{cell::Cell, rc::Rc};

    #[gpui::test]
    fn fallback_prompt_wraps_a_long_detail(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let mut prompt_height = |detail: &str| {
            cx.update(|window, cx| {
                cx.set_prompt_builder(fallback_prompt_renderer);
                drop(window.prompt(PromptLevel::Info, "message", Some(detail), &["Ok"], cx));
                window.draw(cx).clear(cx);
                window
                    .rendered_frame
                    .scene
                    .quads
                    .iter()
                    .find(|quad| quad.background.solid == white())
                    .expect("the prompt should paint its background")
                    .bounds
                    .size
                    .height
            })
        };

        let short = prompt_height("detail");
        let long = prompt_height(&"detail ".repeat(100));
        assert!(long > short, "{long:?} <= {short:?}");
    }

    #[gpui::test]
    fn fallback_prompt_taller_than_the_window_can_be_answered(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let mut answer = cx.update(|window, cx| {
            cx.set_prompt_builder(fallback_prompt_renderer);
            window.prompt(
                PromptLevel::Critical,
                "message",
                Some(&"detail ".repeat(2000)),
                &["Ok"],
                cx,
            )
        });
        cx.run_until_parked();

        let button_bounds = |window: &mut Window| {
            window
                .rendered_frame
                .scene
                .quads
                .iter()
                .rfind(|quad| quad.border_color == opaque_grey(0.2, 0.5))
                .map(|quad| quad.bounds.map(|value| px(value.0 / window.scale_factor())))
        };
        let viewport_size = cx.update(|window, _| {
            assert_eq!(button_bounds(window), None);
            window.viewport_size()
        });

        let center = point(viewport_size.width / 2., viewport_size.height / 2.);
        cx.simulate_mouse_move(center, None, Modifiers::default());
        cx.simulate_event(ScrollEvent {
            position: center,
            delta: ScrollDelta::Pixels(point(px(0.), px(-100_000.))),
            ..Default::default()
        });
        let button = cx
            .update(|window, _| button_bounds(window))
            .expect("the button should scroll into view");
        assert!(
            button.bottom() <= viewport_size.height,
            "{button:?} is outside {viewport_size:?}"
        );
        cx.simulate_click(button.center(), Modifiers::default());
        assert_eq!(answer.try_recv(), Ok(Some(0)));
    }

    #[gpui::test]
    fn fallback_prompt_keeps_clicks_from_the_window_beneath(cx: &mut TestAppContext) {
        struct View(Rc<Cell<usize>>);

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let clicks = self.0.clone();
                div()
                    .id("beneath")
                    .size_full()
                    .on_click(move |_, _, _| clicks.set(clicks.get() + 1))
            }
        }

        let clicks = Rc::new(Cell::new(0));
        let (_, cx) = cx.add_window_view(|_, _| View(clicks.clone()));
        let corner = point(px(5.), px(5.));
        cx.simulate_click(corner, Modifiers::default());
        assert_eq!(clicks.get(), 1);

        cx.update(|window, cx| {
            cx.set_prompt_builder(fallback_prompt_renderer);
            drop(window.prompt(PromptLevel::Info, "message", None, &["Ok"], cx));
            window.draw(cx).clear(cx);
        });
        cx.simulate_click(corner, Modifiers::default());
        assert_eq!(clicks.get(), 1);
    }

    #[cfg(not(target_family = "wasm"))]
    #[gpui::test]
    fn fallback_prompt_is_exposed_to_assistive_technology(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        cx.simulate_accessibility_activation();
        let mut answer = cx.update(|window, cx| {
            cx.set_prompt_builder(fallback_prompt_renderer);
            window.prompt(
                PromptLevel::Warning,
                "Delete the file?",
                Some("This cannot be undone."),
                &["Delete", "Cancel"],
                cx,
            )
        });
        cx.run_until_parked();

        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            let update = window.last_a11y_tree_update().unwrap();
            let nodes_with_role = |role| {
                update
                    .nodes
                    .iter()
                    .filter(move |(_, node)| node.role() == role)
            };
            let (dialog_id, dialog) = nodes_with_role(Role::AlertDialog).next().unwrap();
            assert_eq!(update.focus, *dialog_id);
            assert_eq!(dialog.label(), Some("Delete the file?"));
            assert_eq!(dialog.description(), Some("This cannot be undone."));
            assert_eq!(
                nodes_with_role(Role::Label)
                    .map(|(_, node)| node.value())
                    .collect::<Vec<_>>(),
                [Some("Delete the file?"), Some("This cannot be undone.")]
            );
            assert_eq!(
                nodes_with_role(Role::Button)
                    .map(|(_, node)| node.label())
                    .collect::<Vec<_>>(),
                [Some("Delete"), Some("Cancel")]
            );

            for (_, button) in nodes_with_role(Role::Button) {
                assert!(button.supports_action(accesskit::Action::Focus));
                assert!(button.supports_action(accesskit::Action::Click));
            }
            let (cancel, _) = nodes_with_role(Role::Button).nth(1).unwrap();
            let request = accesskit::ActionRequest {
                action: accesskit::Action::Click,
                target_tree: update.tree_id,
                target_node: *cancel,
                data: None,
            };
            window.handle_a11y_action(request, cx);
        });
        assert_eq!(answer.try_recv(), Ok(Some(1)));
    }

    #[gpui::test]
    fn prompt_keeps_keys_from_the_window_beneath(cx: &mut TestAppContext) {
        use crate::{ParentElement as _, deferred};

        struct View {
            popover: bool,
            focus_handle: FocusHandle,
            keys: Rc<Cell<usize>>,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let keys = self.keys.clone();
                div()
                    .size_full()
                    .track_focus(&self.focus_handle)
                    .on_key_down(move |_, _, _| keys.set(keys.get() + 1))
                    .children(self.popover.then(|| deferred(div().size(px(10.)))))
            }
        }

        for popover in [false, true] {
            let keys = Rc::new(Cell::new(0));
            let (_, cx) = cx.add_window_view(|window, cx| {
                let focus_handle = cx.focus_handle();
                focus_handle.focus(window, cx);
                View {
                    popover,
                    focus_handle,
                    keys: keys.clone(),
                }
            });
            cx.simulate_keystrokes("a");
            assert_eq!(keys.get(), 1);

            let _answer = cx.update(|window, cx| {
                cx.set_prompt_builder(fallback_prompt_renderer);
                window.prompt(PromptLevel::Info, "message", None, &["Ok"], cx)
            });
            cx.run_until_parked();
            cx.simulate_keystrokes("a");
            assert_eq!(keys.get(), 1, "popover: {popover}");
        }
    }

    #[gpui::test]
    fn fallback_prompt_buttons_can_be_chosen_with_the_keyboard(cx: &mut TestAppContext) {
        use crate::{KeyUpEvent, Keystroke};

        let cx = cx.add_empty_window();
        let previous = cx.update(|window, cx| {
            cx.set_prompt_builder(fallback_prompt_renderer);
            let previous = cx.focus_handle();
            window.focus(&previous, cx);
            previous
        });
        for (navigation, activation, expected) in [
            ("tab", "enter", 0),
            ("shift-tab", "space", 1),
            ("tab tab tab", "space", 0),
            ("ctrl-tab tab tab", "enter", 1),
        ] {
            let mut answer = cx.update(|window, cx| {
                window.prompt(PromptLevel::Info, "Выйти?", None, &["Да", "Нет"], cx)
            });
            cx.run_until_parked();
            cx.simulate_keystrokes(navigation);
            cx.simulate_keystrokes(activation);
            assert_eq!(answer.try_recv(), Ok(None));
            cx.simulate_event(KeyUpEvent {
                keystroke: Keystroke::parse(activation).unwrap(),
            });
            assert_eq!(answer.try_recv(), Ok(Some(expected)), "{navigation}");
            cx.update(|window, _| {
                assert!(!window.has_active_prompt());
                assert!(previous.is_focused(window));
            });
        }
    }

    #[gpui::test]
    fn tab_stays_inside_a_custom_prompt(cx: &mut TestAppContext) {
        use crate::{KeyBinding, ParentElement as _};

        crate::actions!(prompt_tab_test, [Tab, TabPrev]);

        struct View(FocusHandle);

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(div().track_focus(&self.0))
            }
        }

        struct TabbingPrompt {
            focus_handle: FocusHandle,
            buttons: [FocusHandle; 2],
        }

        impl EventEmitter<PromptResponse> for TabbingPrompt {}

        impl Focusable for TabbingPrompt {
            fn focus_handle(&self, _: &App) -> FocusHandle {
                self.focus_handle.clone()
            }
        }

        impl Render for TabbingPrompt {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .occlude()
                    .track_focus(&self.focus_handle)
                    .on_action(|_: &Tab, window, cx| window.focus_next(cx))
                    .on_action(|_: &TabPrev, window, cx| window.focus_prev(cx))
                    .children(self.buttons.iter().map(|button| div().track_focus(button)))
            }
        }

        let (beneath, buttons) = cx.update(|cx| {
            let tab_stop = |cx: &mut App| cx.focus_handle().tab_stop(true);
            (tab_stop(cx), [tab_stop(cx), tab_stop(cx)])
        });
        cx.update(|cx| {
            cx.bind_keys([
                KeyBinding::new("tab", Tab, None),
                KeyBinding::new("shift-tab", TabPrev, None),
            ]);
            let buttons = buttons.clone();
            cx.set_prompt_builder(move |_, _, _, _, handle, window, cx| {
                let prompt = cx.new(|cx| TabbingPrompt {
                    focus_handle: cx.focus_handle(),
                    buttons: buttons.clone(),
                });
                handle.with_view(prompt, window, cx)
            });
        });
        let (_, cx) = cx.add_window_view(|_, _| View(beneath.clone()));
        let _answer =
            cx.update(|window, cx| window.prompt(PromptLevel::Info, "message", None, &["Ok"], cx));
        cx.run_until_parked();

        for (keystroke, button) in [
            ("tab", 0),
            ("tab", 1),
            ("tab", 0),
            ("shift-tab", 1),
            ("shift-tab", 0),
            ("shift-tab", 1),
        ] {
            cx.simulate_keystrokes(keystroke);
            cx.update(|window, _| {
                assert!(!beneath.is_focused(window), "{keystroke} left the prompt");
                assert!(buttons[button].is_focused(window), "{keystroke}: {button}");
            });
        }
    }

    #[gpui::test]
    fn answering_a_prompt_removes_it_when_nothing_was_focused(cx: &mut TestAppContext) {
        struct KeyboardPrompt(FocusHandle);

        impl EventEmitter<PromptResponse> for KeyboardPrompt {}

        impl Focusable for KeyboardPrompt {
            fn focus_handle(&self, _: &App) -> FocusHandle {
                self.0.clone()
            }
        }

        impl Render for KeyboardPrompt {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div()
                    .track_focus(&self.0)
                    .debug_selector(|| "prompt".into())
                    .size_full()
                    .on_key_down(cx.listener(|_, _, _, cx| cx.emit(PromptResponse(0))))
            }
        }

        cx.update(|cx| {
            cx.set_prompt_builder(|_, _, _, _, handle, window, cx| {
                let prompt = cx.new(|cx| KeyboardPrompt(cx.focus_handle()));
                handle.with_view(prompt, window, cx)
            });
        });
        let (_, cx) = cx.add_window_view(|_, _| Empty);
        let mut answer = cx.update(|window, cx| {
            assert_eq!(window.focused(cx), None);
            window.prompt(PromptLevel::Info, "message", None, &["Ok"], cx)
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("prompt").is_some());
        let focus = cx.update(|window, cx| window.focused(cx).unwrap());

        cx.simulate_keystrokes("enter");
        assert_eq!(answer.try_recv(), Ok(Some(0)));
        assert!(cx.debug_bounds("prompt").is_none());
        cx.update(|window, _| assert!(!focus.is_focused(window)));
    }

    #[gpui::test]
    fn custom_prompt_shows_the_tooltips_of_its_elements(cx: &mut TestAppContext) {
        struct Tooltip(&'static str);

        impl Render for Tooltip {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let name = self.0;
                div().debug_selector(move || name.into()).size(px(10.))
            }
        }

        fn button(tooltip: &'static str) -> impl IntoElement {
            div()
                .id(tooltip)
                .size(px(50.))
                .tooltip(move |_, cx| cx.new(|_| Tooltip(tooltip)).into())
        }

        struct Beneath;

        impl Render for Beneath {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                button("beneath")
            }
        }

        struct PromptWithTooltip(FocusHandle);

        impl EventEmitter<PromptResponse> for PromptWithTooltip {}

        impl Focusable for PromptWithTooltip {
            fn focus_handle(&self, _: &App) -> FocusHandle {
                self.0.clone()
            }
        }

        impl Render for PromptWithTooltip {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .occlude()
                    .track_focus(&self.0)
                    .child(button("prompt"))
            }
        }

        cx.update(|cx| {
            cx.set_prompt_builder(|_, _, _, _, handle, window, cx| {
                let prompt = cx.new(|cx| PromptWithTooltip(cx.focus_handle()));
                handle.with_view(prompt, window, cx)
            });
        });
        let (_, cx) = cx.add_window_view(|_, _| Beneath);
        let hover = |x: f32, cx: &mut crate::VisualTestContext| {
            cx.simulate_mouse_move(point(px(x), px(10.)), None, Modifiers::default());
            cx.executor()
                .advance_clock(std::time::Duration::from_millis(500));
            cx.run_until_parked();
        };
        hover(10., cx);
        assert!(cx.debug_bounds("beneath").is_some());

        let _answer =
            cx.update(|window, cx| window.prompt(PromptLevel::Info, "message", None, &["Ok"], cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("beneath").is_none());

        hover(20., cx);
        assert!(cx.debug_bounds("prompt").is_some());
        assert!(cx.debug_bounds("beneath").is_none());
    }
}
