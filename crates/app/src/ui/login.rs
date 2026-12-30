//! Sign in, or create an account with an invite code.

use gpui::prelude::FluentBuilder;
use gpui::{
    AppContext, Context, Div, Entity, EventEmitter, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{Sizable, Size};
use nerve_app::client::{Api, ClientError, normalize_server};
use nerve_app::config::SavedSession;
use nerve_proto::AuthResponse;
use nerve_tls::{Identity, Refused, read_invite};

use super::art::{Landscape, landscape};
use super::widgets::{accent, choice, choices, text_button};
use super::{Session, frame, on_tokio, palette, save_session, this_version};

pub enum LoginEvent {
    SignedIn(Session),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    SignIn,
    Join,
}

/// Whether to trust the server that answers. So far it got nothing from us.
struct Question {
    /// Its address, as in [`Api::base`].
    server: String,
    identity: Identity,
    /// This computer knew another one at this address.
    changed: bool,
}

pub struct LoginView {
    mode: Mode,
    /// Who has to answer at which address.
    known: Option<(String, Identity)>,
    question: Option<Question>,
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
            // Older versions saved it without encryption.
            .map(|s| normalize_server(&s.server).unwrap_or_else(|_| s.server.clone()))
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

        let known = saved.and_then(|s| Some((server_text.clone(), s.identity?)));
        let has_user = !username_text.is_empty();
        let view = Self {
            mode: Mode::SignIn,
            known,
            question: None,
            server: field("127.0.0.1:7878", server_text, false, window, cx),
            username: field("your username", username_text, false, window, cx),
            password: field("password", String::new(), true, window, cx),
            invite: field(
                "paste all of the invite code",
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
        let api = match self.api(&server, &invite) {
            Ok(api) => api,
            Err(err) => {
                self.error = Some(err.into());
                cx.notify();
                return;
            }
        };

        self.busy = true;
        self.error = None;
        self.notice = None;
        self.question = None;
        cx.notify();
        let request = async move {
            match mode {
                Mode::SignIn => {
                    let reply = api.login(&username, &password).await;
                    (api, reply)
                }
                Mode::Join => {
                    api.join(&invite, &username, Some(&display_name), &password)
                        .await
                }
            }
        };
        let reply = on_tokio(cx, request);
        cx.spawn(async move |this, cx| {
            let (api, reply) = reply.await;
            let _ = this.update(cx, |this, cx| this.answered(api, reply, cx));
        })
        .detach();
    }

    /// The way to that server, which will only talk to the right one.
    fn api(&self, server: &str, invite: &str) -> Result<Api, String> {
        let base = normalize_server(server).map_err(|err| err.to_string())?;
        let invited = match self.mode {
            Mode::Join => read_invite(invite).map_err(|err| err.to_string())?.1,
            Mode::SignIn => None,
        };
        let known = self.known.as_ref().filter(|(at, _)| *at == base);
        let identity = invited.or_else(|| known.map(|(_, identity)| identity.clone()));
        Api::known(&base, identity).map_err(|err| err.to_string())
    }

    fn answered(
        &mut self,
        api: Api,
        reply: Result<AuthResponse, ClientError>,
        cx: &mut Context<Self>,
    ) {
        self.busy = false;
        match reply {
            Ok(auth) => {
                save_session(
                    cx,
                    &SavedSession {
                        server: api.base().to_owned(),
                        username: auth.user.username.clone(),
                        token: Some(auth.token.clone()),
                        identity: api.identity().cloned(),
                    },
                );
                cx.emit(LoginEvent::SignedIn(Session {
                    api: api.with_token(auth.token),
                    user: auth.user,
                }));
            }
            // An invite says for sure which server it is for.
            Err(ClientError::Refused(Refused::Changed(_))) if self.invited(&api, cx) => {
                let error = "Another server answers there than the one this invite is for. \
                             Nothing was sent to it.";
                self.error = Some(error.into());
            }
            Err(ClientError::Refused(Refused::Unknown(identity))) => {
                self.ask(&api, identity, false);
            }
            Err(ClientError::Refused(Refused::Changed(identity))) => {
                self.ask(&api, identity, true);
            }
            Err(err) => self.error = Some(err.to_string().into()),
        }
        cx.notify();
    }

    /// Whether it was the invite that said who the server is.
    fn invited(&self, api: &Api, cx: &Context<Self>) -> bool {
        let invite = Self::value(&self.invite, cx);
        let said = read_invite(&invite).ok().and_then(|(_, identity)| identity);
        self.mode == Mode::Join && said.is_some() && said.as_ref() == api.identity()
    }

    fn ask(&mut self, api: &Api, identity: Identity, changed: bool) {
        self.question = Some(Question {
            server: api.base().to_owned(),
            identity,
            changed,
        });
    }

    /// The answer is yes; go on with what was typed in.
    fn trust(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(question) = self.question.take() {
            self.known = Some((question.server, question.identity));
            self.submit(window, cx);
        }
    }

    fn question(&self, question: &Question, tight: bool, cx: &mut Context<Self>) -> Div {
        let (title, before, after, yes) = if question.changed {
            (
                "Careful: this is another server",
                "Not the one that this computer knows is answering. Either the server was set up \
                 anew, or someone is in between. Its identity is now:",
                "Only go on if whoever runs the server confirms these letters.",
                "It's confirmed, sign in",
            )
        } else {
            (
                "Is this the right server?",
                "This computer hasn't met it yet. Its identity is:",
                "Every invite to the right server ends in the same letters. If in doubt, ask \
                 whoever runs it.",
                "Yes, sign in",
            )
        };
        let yes = if self.mode == Mode::Join {
            "Yes, create account"
        } else {
            yes
        };
        let text = |text: &'static str| div().text_color(palette::soft()).child(text);
        let button = |name, label| {
            text_button(name, label)
                .h(px(if tight { 42. } else { 48. }))
                .text_size(px(16.))
        };
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(if tight { 8. } else { 14. }))
            .child(
                div()
                    .debug_selector(|| "question".into())
                    .text_size(px(18.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(if question.changed {
                        palette::danger()
                    } else {
                        gpui::white()
                    })
                    .child(title),
            )
            .child(text(before))
            .child(
                div()
                    .debug_selector(|| "identity".into())
                    .px(px(14.))
                    .py(px(10.))
                    .rounded(px(13.))
                    .bg(palette::card())
                    .text_size(px(17.))
                    .font_weight(FontWeight::BOLD)
                    .child(question.identity.to_string()),
            )
            .child(text(after))
            .child(text("It hasn't got your password."))
            .child(
                button("trust", yes)
                    // What is safe stands out.
                    .map(|d| if question.changed { d } else { accent(d) })
                    .on_click(cx.listener(|this, _, window, cx| this.trust(window, cx))),
            )
            .child(
                button("distrust", "Back")
                    .map(|d| if question.changed { accent(d) } else { d })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.question = None;
                        cx.notify();
                    })),
            )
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
            );
        let form = match &self.question {
            Some(question) => form.child(self.question(question, tight, cx)),
            None => form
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
                .child(submit),
        };

        div()
            .relative()
            .size_full()
            .bg(palette::night())
            .child(landscape(Landscape::Tall))
            .child(
                frame::moves_window("title-bar")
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
            // For whoever has to say which one they have.
            .child(
                div()
                    .absolute()
                    .bottom(px(12.))
                    .right(px(18.))
                    .text_size(px(13.))
                    .text_color(palette::soft())
                    .child(this_version()),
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
    fn the_top_moves_the_window(cx: &mut TestAppContext) {
        let (_, cx) = open(cx);
        let top = place(cx, "title-bar").center();
        assert!(frame::moves_when_pressed(top, cx));
    }

    const RIGHT: &str = "abcd-efgh-ijkl-mnop-qrst-uvwx";
    const OTHER: &str = "xwvu-tsrq-ponm-lkji-hgfe-dcba";

    /// Lets a server with this identity answer; it isn't the expected one.
    fn answer(view: &Entity<LoginView>, cx: &mut VisualTestContext, invite: &str, changed: bool) {
        view.update(cx, |view, cx| {
            let api = view.api("192.168.10.3:7878", invite).unwrap();
            let identity = OTHER.parse().unwrap();
            let why = if changed {
                Refused::Changed(identity)
            } else {
                Refused::Unknown(identity)
            };
            view.answered(api, Err(ClientError::Refused(why)), cx);
        });
        cx.run_until_parked();
    }

    /// In every window, with all of the question and both answers in sight.
    #[gpui::test]
    fn a_new_server_is_asked_about(cx: &mut TestAppContext) {
        let (view, cx) = open(cx);
        for (width, height) in [(1180., 760.), (760., 480.), (1024., 660.)] {
            cx.simulate_resize(size(px(width), px(height)));
            for changed in [false, true] {
                answer(&view, cx, "", changed);
                let what = format!("{width}×{height}, {changed}");
                let form = place(cx, "sign-in");
                let inside = Bounds::new(gpui::Point::default(), size(px(width), px(height)));
                assert!(form.is_contained_within(&inside), "{what}: {form:?}");
                for part in ["question", "identity", "trust", "distrust"] {
                    let part_at = place(cx, part);
                    assert!(
                        part_at.is_contained_within(&form),
                        "{what}: {part} {part_at:?}"
                    );
                }
                click(cx, "distrust");
                view.read_with(cx, |view, _| {
                    assert!(view.question.is_none() && view.known.is_none(), "{what}");
                });
            }
        }
    }

    #[gpui::test]
    fn only_yes_makes_it_the_right_one(cx: &mut TestAppContext) {
        let (view, cx) = open(cx);
        answer(&view, cx, "", false);
        // Nothing is typed in, so signing in stops there; the answer counts.
        click(cx, "trust");
        view.read_with(cx, |view, _| {
            let identity = |server| view.api(server, "").unwrap().identity().cloned();
            assert_eq!(identity("192.168.10.3:7878"), OTHER.parse().ok());
            assert_eq!(identity("http://192.168.10.3:7878/"), OTHER.parse().ok());
            // Not for any other address.
            assert_eq!(identity("192.168.10.4:7878"), None);
        });
    }

    #[gpui::test]
    fn an_invite_leaves_no_question(cx: &mut TestAppContext) {
        let (view, cx) = open(cx);
        click(cx, "tab-join");
        let invite = format!("p4hktykpjw-{RIGHT}");
        view.read_with(cx, |view, _| {
            let api = view.api("nerve.example", &invite).unwrap();
            assert_eq!(api.identity(), RIGHT.parse().ok().as_ref());
            assert!(view.api("nerve.example", &invite[..20]).is_err());
        });
        // Another server answers: that's an error, not something to agree to.
        cx.update(|window, cx| {
            let input = view.read(cx).invite.clone();
            input.update(cx, |input, cx| input.set_value(invite.clone(), window, cx));
        });
        answer(&view, cx, &invite, true);
        view.read_with(cx, |view, _| {
            assert!(view.question.is_none());
            assert!(view.error.as_ref().unwrap().contains("Another server"));
        });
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
