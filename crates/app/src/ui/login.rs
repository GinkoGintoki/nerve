//! Sign in, or create an account with an invite code.

use gpui::prelude::FluentBuilder;
use gpui::{
    AppContext, Context, Div, Entity, EventEmitter, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{Sizable, Size};
use nerve_app::client::Api;
use nerve_app::config::SavedSession;

use super::art::{Landscape, landscape};
use super::widgets::{accent, choice, choices, text_button};
use super::{Session, frame, on_tokio, palette, save_session};

pub enum LoginEvent {
    SignedIn(Session),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    SignIn,
    Join,
}

pub struct LoginView {
    mode: Mode,
    server: Entity<InputState>,
    username: Entity<InputState>,
    password: Entity<InputState>,
    invite: Entity<InputState>,
    display_name: Entity<InputState>,
    busy: bool,
    error: Option<SharedString>,
    notice: Option<SharedString>,
}

impl EventEmitter<LoginEvent> for LoginView {}

impl LoginView {
    pub fn new(saved: Option<SavedSession>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let server_text = saved
            .as_ref()
            .map(|s| s.server.clone())
            .unwrap_or_else(|| "127.0.0.1:7878".into());
        let username_text = saved
            .as_ref()
            .map(|s| s.username.clone())
            .unwrap_or_default();

        let field = |placeholder: &'static str,
                     value: String,
                     masked: bool,
                     window: &mut Window,
                     cx: &mut Context<Self>| {
            let state = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .masked(masked)
                    .default_value(value)
            });
            cx.subscribe_in(
                &state,
                window,
                |this: &mut Self, _, event: &InputEvent, window, cx| match event {
                    InputEvent::PressEnter { .. } => this.submit(window, cx),
                    InputEvent::Change => {
                        if this.error.take().is_some() {
                            cx.notify();
                        }
                    }
                    _ => {}
                },
            )
            .detach();
            state
        };

        let has_user = !username_text.is_empty();
        let view = Self {
            mode: Mode::SignIn,
            server: field("127.0.0.1:7878", server_text, false, window, cx),
            username: field("your username", username_text, false, window, cx),
            password: field("password", String::new(), true, window, cx),
            invite: field(
                "invite code, e.g. p4hktykpjw",
                String::new(),
                false,
                window,
                cx,
            ),
            display_name: field("optional", String::new(), false, window, cx),
            busy: false,
            error: None,
            notice: None,
        };
        // Put the cursor where typing is most likely to start.
        let first = if has_user {
            &view.password
        } else {
            &view.username
        };
        first.update(cx, |input, cx| input.focus(window, cx));
        view
    }

    pub fn set_notice(&mut self, notice: impl Into<SharedString>) {
        self.notice = Some(notice.into());
    }

    fn value(input: &Entity<InputState>, cx: &Context<Self>) -> String {
        input.read(cx).value().to_string()
    }

    fn switch(&mut self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        self.mode = mode;
        self.error = None;
        let target = match mode {
            Mode::SignIn => &self.username,
            Mode::Join => &self.invite,
        };
        target.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    fn submit(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let server = Self::value(&self.server, cx);
        let username = Self::value(&self.username, cx);
        let password = Self::value(&self.password, cx);
        let invite = Self::value(&self.invite, cx);
        let display_name = Self::value(&self.display_name, cx);
        let mode = self.mode;

        let missing = match mode {
            _ if username.trim().is_empty() => Some("enter a username"),
            _ if password.is_empty() => Some("enter a password"),
            Mode::Join if invite.trim().is_empty() => Some("enter the invite code you got"),
            _ => None,
        };
        if let Some(missing) = missing {
            self.error = Some(missing.into());
            cx.notify();
            return;
        }
        let api = match Api::new(&server) {
            Ok(api) => api,
            Err(err) => {
                self.error = Some(err.to_string().into());
                cx.notify();
                return;
            }
        };

        self.busy = true;
        self.error = None;
        self.notice = None;
        cx.notify();
        let request = {
            let api = api.clone();
            async move {
                match mode {
                    Mode::SignIn => api.login(&username, &password).await,
                    Mode::Join => {
                        api.register(&invite, &username, Some(&display_name), &password)
                            .await
                    }
                }
            }
        };
        let reply = on_tokio(cx, request);
        cx.spawn(async move |this, cx| {
            let reply = reply.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match reply {
                    Ok(auth) => {
                        save_session(
                            cx,
                            &SavedSession {
                                server: api.base().to_owned(),
                                username: auth.user.username.clone(),
                                token: Some(auth.token.clone()),
                            },
                        );
                        cx.emit(LoginEvent::SignedIn(Session {
                            api: api.with_token(auth.token),
                            user: auth.user,
                        }));
                    }
                    Err(err) => this.error = Some(err.to_string().into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn tab(
        &self,
        mode: Mode,
        name: &'static str,
        label: &'static str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        choice(name, label, self.mode == mode)
            .on_click(cx.listener(move |this, _, window, cx| this.switch(mode, window, cx)))
    }
}

/// Below this height of the window, the form gets smaller to fit.
const ROOM_FOR_FORM: f32 = 650.;
/// Left of the form. On a Mac, the window's buttons are there: in a low window
/// the form reaches up to them.
const LEFT_OF_FORM: f32 = if frame::LEFT_OF_TOP_ROW > 0. {
    frame::LEFT_OF_TOP_ROW + 14.
} else {
    28.
};

fn labeled(label: &'static str, input: &Entity<InputState>, tight: bool) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(5.))
        .child(
            div()
                .text_size(px(14.))
                .font_weight(FontWeight::BOLD)
                .text_color(palette::soft())
                .child(label),
        )
        .child(
            // Its own `h` is for text with several lines only.
            Input::new(input)
                .with_size(if tight { Size::Medium } else { Size::Large })
                .text_size(px(15.))
                .px(px(14.))
                .rounded(px(13.))
                .bg(palette::card()),
        )
}

impl Render for LoginView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let joining = self.mode == Mode::Join;
        let (welcome, action) = if joining {
            (
                "Join your friends' server with an invite code.",
                "Create account",
            )
        } else {
            ("Welcome back.", "Sign in")
        };
        let tight = window.viewport_size().height < px(ROOM_FOR_FORM);
        let action = if self.busy { "One moment…" } else { action };
        let submit = accent(text_button("submit", action))
            .h(px(if tight { 42. } else { 48. }))
            .mt(px(4.))
            .text_size(px(16.))
            .when(self.busy, |d| d.opacity(0.6).cursor_default())
            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx)));

        let form = div()
            .id("sign-in")
            .debug_selector(|| "sign-in".into())
            .occlude()
            .w(px(400.))
            .max_h_full()
            .overflow_y_scroll()
            .px(px(30.))
            .py(px(if tight { 14. } else { 26. }))
            .rounded(px(28.))
            .bg(palette::glass())
            .flex()
            .flex_col()
            .gap(px(if tight { 8. } else { 14. }))
            .child(
                div()
                    .flex_none()
                    .child(
                        div()
                            .text_size(px(if tight { 26. } else { 34. }))
                            .line_height(px(if tight { 32. } else { 40. }))
                            .font_weight(FontWeight::EXTRA_BOLD)
                            .text_color(gpui::white())
                            .child("Nerve"),
                    )
                    .when(!tight, |d| {
                        d.child(
                            div()
                                .whitespace_nowrap()
                                .text_color(palette::soft())
                                .child(welcome),
                        )
                    }),
            )
            .child(
                choices()
                    .flex_none()
                    .child(self.tab(Mode::SignIn, "tab-sign-in", "Sign in", cx))
                    .child(self.tab(Mode::Join, "tab-join", "Join with invite", cx)),
            )
            .when_some(self.notice.clone(), |d, notice| {
                d.child(
                    div()
                        .flex_none()
                        .text_color(palette::accent())
                        .child(notice),
                )
            })
            .child(labeled("Server", &self.server, tight).flex_none())
            .when(joining, |d| {
                d.child(labeled("Invite code", &self.invite, tight).flex_none())
            })
            .child(
                div()
                    .flex_none()
                    .flex()
                    .gap(px(12.))
                    .child(labeled("Username", &self.username, tight))
                    .when(joining, |d| {
                        d.child(labeled("Display name", &self.display_name, tight))
                    }),
            )
            .child(labeled("Password", &self.password, tight).flex_none())
            .when_some(self.error.clone(), |d, error| {
                d.child(
                    div()
                        .flex_none()
                        .debug_selector(|| "error".into())
                        .text_color(palette::danger())
                        .child(error),
                )
            })
            .child(submit);

        div()
            .relative()
            .size_full()
            .bg(palette::night())
            .child(landscape(Landscape::Tall))
            .child(
                frame::moves_window(div().id("title-bar"))
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .h(px(60.)),
            )
            .child(
                div()
                    .absolute()
                    .top(px(8.))
                    .right(px(10.))
                    .children(frame::buttons(window)),
            )
            .child(
                div()
                    .size_full()
                    .pl(px(LEFT_OF_FORM))
                    .pr(px(28.))
                    .py(px(10.))
                    .flex()
                    .items_center()
                    // Always as high as the longer of the two forms, so that
                    // choosing one doesn't move what the mouse points at.
                    .child(
                        div()
                            .h(px(616.))
                            .max_h_full()
                            .flex()
                            .items_start()
                            .child(form),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Bounds, Modifiers, Pixels, TestAppContext, VisualTestContext, size};
    use gpui_component::Root;

    use super::*;

    fn open(cx: &mut TestAppContext) -> (Entity<LoginView>, &mut VisualTestContext) {
        cx.update(gpui_component::init);
        let mut view = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let login = AppContext::new(cx, |cx| LoginView::new(None, window, cx));
            view = Some(login.clone());
            Root::new(login, window, cx)
        });
        (view.unwrap(), cx)
    }

    fn place(cx: &mut VisualTestContext, what: &'static str) -> Bounds<Pixels> {
        cx.debug_bounds(what).expect(what)
    }

    fn click(cx: &mut VisualTestContext, what: &'static str) {
        let place = place(cx, what).center();
        cx.simulate_click(place, Modifiers::default());
        cx.run_until_parked();
    }

    /// In every window, down to the smallest one.
    #[gpui::test]
    fn both_forms_fit_and_the_choice_stays_in_place(cx: &mut TestAppContext) {
        let (view, cx) = open(cx);
        for (width, height) in [(1180., 760.), (760., 480.), (1024., 660.), (1920., 1080.)] {
            let whole = size(px(width), px(height));
            cx.simulate_resize(whole);
            let mut tabs = Vec::new();
            for tab in ["tab-join", "tab-sign-in"] {
                click(cx, tab);
                let what = format!("{tab}, {width}×{height}");
                let form = place(cx, "sign-in");
                let inside = Bounds::new(gpui::Point::default(), whole);
                assert!(form.is_contained_within(&inside), "{what}: {form:?}");
                assert!(form.left() >= px(frame::LEFT_OF_TOP_ROW), "{what}");
                let submit = place(cx, "submit");
                assert!(submit.is_contained_within(&form), "{what}: {submit:?}");
                tabs.push(place(cx, "tab-join"));
            }
            assert_eq!(tabs[0], tabs[1], "{width}×{height}: the choice moves");
        }
        assert!(view.read_with(cx, |view, _| view.mode == Mode::SignIn));
    }

    #[gpui::test]
    fn what_is_missing_is_said(cx: &mut TestAppContext) {
        let (view, cx) = open(cx);
        click(cx, "submit");
        assert!(view.read_with(cx, |view, _| view.error.is_some()));
        let (error, submit) = (place(cx, "error"), place(cx, "submit"));
        assert!(error.bottom() <= submit.top());
        // Typing takes it back.
        cx.simulate_input("nova");
        assert!(view.read_with(cx, |view, _| view.error.is_none()));
    }
}
