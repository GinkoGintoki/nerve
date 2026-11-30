//! Sign in, or create an account with an invite code.

use gpui::prelude::FluentBuilder;
use gpui::{
    AppContext, Context, Entity, EventEmitter, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use gpui_component::Disableable;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input, InputEvent, InputState};
use nerve_app::client::Api;
use nerve_app::config::SavedSession;

use super::{Session, on_tokio, palette, save_session};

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
            display_name: field(
                "how friends see you (optional)",
                String::new(),
                false,
                window,
                cx,
            ),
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

    fn tab(&self, mode: Mode, label: &'static str, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.mode == mode;
        div()
            .id(label)
            .flex_1()
            .py_1p5()
            .rounded_md()
            .text_center()
            .text_sm()
            .cursor_pointer()
            .when(active, |d| {
                d.bg(palette::selected()).text_color(palette::text())
            })
            .when(!active, |d| {
                d.text_color(palette::muted())
                    .hover(|d| d.text_color(palette::text()))
            })
            .on_click(cx.listener(move |this, _, window, cx| this.switch(mode, window, cx)))
            .child(label)
    }
}

fn labeled(label: &'static str, input: &Entity<InputState>) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette::muted())
                .child(label),
        )
        .child(Input::new(input))
}

impl Render for LoginView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let joining = self.mode == Mode::Join;
        let action = if joining { "Create account" } else { "Sign in" };

        let card = div()
            .w(px(380.))
            .p_6()
            .rounded_xl()
            .bg(palette::panel())
            .border_1()
            .border_color(palette::border())
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(28.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(palette::accent())
                            .child("Nerve"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(palette::muted())
                            .child(if joining {
                                "Join your friends' server with an invite code."
                            } else {
                                "Welcome back."
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap_1()
                    .p_1()
                    .rounded_lg()
                    .bg(palette::sidebar())
                    .child(self.tab(Mode::SignIn, "Sign in", cx))
                    .child(self.tab(Mode::Join, "Join with invite", cx)),
            )
            .when_some(self.notice.clone(), |d, notice| {
                d.child(div().text_sm().text_color(palette::muted()).child(notice))
            })
            .child(labeled("SERVER", &self.server))
            .when(joining, |d| d.child(labeled("INVITE CODE", &self.invite)))
            .child(labeled("USERNAME", &self.username))
            .when(joining, |d| {
                d.child(labeled("DISPLAY NAME", &self.display_name))
            })
            .child(labeled("PASSWORD", &self.password))
            .when_some(self.error.clone(), |d, error| {
                d.child(div().text_sm().text_color(palette::danger()).child(error))
            })
            .child(
                Button::new("submit")
                    .primary()
                    .label(action)
                    .loading(self.busy)
                    .disabled(self.busy)
                    .w_full()
                    .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
            );

        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(palette::bg())
            .child(card)
    }
}
