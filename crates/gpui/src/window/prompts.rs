use std::{ops::Deref, rc::Rc};

use futures::channel::oneshot;

use crate::{
    AnyView, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, ParentElement, PromptButton, PromptLevel, Render,
    StatefulInteractiveElement, Styled, div, opaque_grey, white,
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
        let mut sender = Some(self.sender);
        // A prompt that replaces another one returns focus to where the first one found it.
        let previous_focus = match &window.prompt {
            Some(replaced) => replaced.previous_focus.clone(),
            None => window.focused(cx),
        };
        let window_handle = window.window_handle();
        // Один и тот же Entity может использоваться в нескольких диалогах.
        let prompt_view = Rc::new(AnyView::from(view.clone()));
        let response_view = Rc::downgrade(&prompt_view);
        cx.subscribe(&view, move |_, e: &PromptResponse, cx| {
            let Some(sender) = sender.take() else {
                return;
            };
            sender.send(e.0).ok();

            let Some(response_view) = response_view.upgrade() else {
                return;
            };
            window_handle
                .update(cx, |_, window, cx| {
                    if window
                        .prompt
                        .as_ref()
                        .is_some_and(|active| Rc::ptr_eq(&active.view, &response_view))
                    {
                        let previous_focus = window
                            .prompt
                            .take()
                            .and_then(|prompt| prompt.previous_focus);
                        if let Some(previous_focus) = previous_focus {
                            window.focus(&previous_focus, cx);
                        }
                    }
                })
                .ok();
        })
        .detach();

        window.focus(&view.focus_handle(cx), cx);

        RenderablePromptHandle {
            view: prompt_view,
            previous_focus,
        }
    }
}

/// A prompt handle capable of being rendered in a window.
pub struct RenderablePromptHandle {
    pub(crate) view: Rc<AnyView>,
    previous_focus: Option<FocusHandle>,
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
            .cursor_default()
            .track_focus(&self.focus)
            .w_72()
            .bg(white())
            .rounded_lg()
            .overflow_hidden()
            .p_3()
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .justify_around()
                    .child(div().overflow_hidden().child(self.message.clone())),
            )
            .children(self.detail.clone().map(|detail| {
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .justify_around()
                    .text_sm()
                    .mb_2()
                    .child(div().child(detail))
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
                        div()
                            .w_full()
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
        Context, InteractiveElement as _, IntoElement, Modifiers, PromptLevel, Render,
        StatefulInteractiveElement as _, Styled as _, TestAppContext, Window, div,
        fallback_prompt_renderer, point, px,
    };
    use std::{cell::Cell, rc::Rc};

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
}
