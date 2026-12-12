//! The main screen: channels on the left, messages in the middle, members on
//! the right.

mod stream;
#[cfg(test)]
mod tests;
mod voice;

use std::time::{Duration, Instant};

use chrono::{Local, TimeZone};
use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, AppContext, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, FontWeight,
    InteractiveElement, IntoElement, ListAlignment, ListState, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Window, div, list, px,
};
use gpui_component::Sizable;
use gpui_component::WindowExt;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::notification::Notification;
use nerve_app::client::{Api, Gateway, GatewayUpdate, PAGE_SIZE, Page, new_nonce};
use nerve_app::config::SavedSession;
use nerve_app::state::{Change, Chat, continues, splice_between};
use nerve_proto::{
    ChannelId, ChannelKind, ClientEvent, MESSAGE_MAX, Message, MessageId, Role, User,
};

use super::{avatar, on_tokio, palette, save_session, saved_session};

gpui::actions!(chat, [Send]);

pub enum ChatEvent {
    SignedOut { notice: Option<SharedString> },
}

#[derive(Debug, Clone, PartialEq)]
enum Connection {
    Connecting { attempt: u32 },
    Online,
    Lost { reason: String, retry_at: Instant },
}

/// One line in the message list.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Row {
    /// "Beginning of #channel" or "loading older…".
    Header,
    Message(MessageId),
    Pending(String),
}

pub struct ChatView {
    api: Api,
    gateway: Option<Gateway>,
    chat: Chat,
    connection: Connection,
    server_name: SharedString,
    current: Option<ChannelId>,
    rows: Vec<Row>,
    list: ListState,
    composer: Entity<InputState>,
    /// The channel the composer's placeholder names.
    placeholder_for: Option<ChannelId>,
    new_channel: Option<Entity<InputState>>,
    loading_older: bool,
    last_typing_sent: Option<Instant>,
    shown_typing: usize,
    voice: voice::VoiceUi,
    /// Has the keyboard while a stream takes the composer's place, so the
    /// push-to-talk key still works.
    stream_focus: FocusHandle,
    /// Whether the stream was showing when last drawn.
    stream_shown: bool,
}

impl EventEmitter<ChatEvent> for ChatView {}

impl ChatView {
    pub fn new(api: Api, user: Option<User>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let composer = cx.new(|cx| {
            InputState::new(window, cx)
                .auto_grow(1, 8)
                .placeholder("Message")
        });
        cx.subscribe_in(&composer, window, |this, _, event: &InputEvent, _, cx| {
            if let InputEvent::Change = event {
                this.maybe_send_typing(cx);
            }
        })
        .detach();
        composer.update(cx, |input, cx| input.focus(window, cx));

        let list = ListState::new(0, ListAlignment::Bottom, px(800.));
        let this = cx.entity().downgrade();
        list.set_scroll_handler(move |event, _, cx| {
            if event.visible_range.start == 0 {
                let _ = this.update(cx, |view, cx| view.load_older(cx));
            }
        });

        let mut view = Self {
            api: api.clone(),
            gateway: None,
            chat: {
                let mut chat = Chat::default();
                chat.me = user;
                chat
            },
            connection: Connection::Connecting { attempt: 1 },
            server_name: "Nerve".into(),
            current: None,
            rows: Vec::new(),
            list,
            composer,
            placeholder_for: None,
            new_channel: None,
            loading_older: false,
            last_typing_sent: None,
            shown_typing: 0,
            voice: voice::VoiceUi::new(cx),
            stream_focus: cx.focus_handle(),
            stream_shown: false,
        };
        view.connect(cx);

        let info = on_tokio(cx, async move { api.info().await });
        cx.spawn(async move |this, cx| {
            if let Ok(info) = info.await {
                let _ = this.update(cx, |this, cx| {
                    this.server_name = info.name.into();
                    cx.notify();
                });
            }
        })
        .detach();

        // Typing indicators expire on their own; check once a second.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let alive = this.update(cx, |this, cx| {
                    let typing = this.typing_names().len();
                    if typing != this.shown_typing
                        || matches!(this.connection, Connection::Lost { .. })
                    {
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
        view
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        let Some(token) = self.api.token().map(str::to_owned) else {
            return;
        };
        let runtime = cx.global::<super::Globals>().runtime.clone();
        let (gateway, mut updates) = Gateway::spawn(&runtime, self.api.gateway_url(), token);
        self.gateway = Some(gateway);
        cx.spawn(async move |this, cx| {
            while let Some(update) = updates.recv().await {
                if this
                    .update(cx, |this, cx| this.on_gateway(update, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn on_gateway(&mut self, update: GatewayUpdate, cx: &mut Context<Self>) {
        match update {
            GatewayUpdate::Connecting { attempt } => {
                self.connection = Connection::Connecting { attempt };
            }
            GatewayUpdate::Disconnected { reason, retry_in } => {
                self.voice_gateway_lost();
                self.connection = Connection::Lost {
                    reason,
                    retry_at: Instant::now() + retry_in,
                };
            }
            GatewayUpdate::Unauthorized => {
                self.sign_out_locally(cx);
                cx.emit(ChatEvent::SignedOut {
                    notice: Some("Your session has ended. Please sign in again.".into()),
                });
                return;
            }
            GatewayUpdate::Event(event) => match self.apply_event(*event, cx) {
                Change::Everything => {
                    self.connection = Connection::Online;
                    self.voice_gateway_back(cx);
                    let keep = self.current.filter(|id| {
                        self.chat
                            .channel(*id)
                            .is_some_and(|c| c.kind == ChannelKind::Text)
                    });
                    self.current = keep.or_else(|| self.chat.first_text_channel());
                    self.rows.clear();
                    self.list.reset(0);
                    if let Some(id) = self.current {
                        self.load_latest(id, cx);
                    }
                    self.sync_rows();
                }
                Change::Messages(id) if Some(id) == self.current => self.sync_rows(),
                Change::Channels => {
                    if self
                        .current
                        .is_some_and(|id| self.chat.channel(id).is_none())
                        && let Some(first) = self.chat.first_text_channel()
                    {
                        self.select(first, cx);
                    }
                }
                _ => {}
            },
        }
        cx.notify();
    }

    // ── Data loading ────────────────────────────────────────────────────

    fn load_latest(&mut self, channel: ChannelId, cx: &mut Context<Self>) {
        let api = self.api.clone();
        let page = on_tokio(cx, async move { api.messages(channel, Page::Latest).await });
        cx.spawn(async move |this, cx| {
            let page = page.await;
            let _ = this.update(cx, |this, cx| {
                match page {
                    Ok(page) => {
                        this.chat.latest_loaded(channel, page, PAGE_SIZE as usize);
                        if this.current == Some(channel) {
                            this.sync_rows();
                        }
                    }
                    Err(err) => this.notify_error(format!("Couldn't load messages: {err}"), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn load_older(&mut self, cx: &mut Context<Self>) {
        let Some(channel) = self.current else { return };
        let Some(log) = self.chat.log(channel) else {
            return;
        };
        if self.loading_older || !log.loaded || !log.has_older {
            return;
        }
        let Some(oldest) = self.chat.oldest_loaded(channel) else {
            return;
        };
        self.loading_older = true;
        let api = self.api.clone();
        let page = on_tokio(cx, async move {
            api.messages(channel, Page::Before(oldest)).await
        });
        cx.spawn(async move |this, cx| {
            let page = page.await;
            let _ = this.update(cx, |this, cx| {
                this.loading_older = false;
                match page {
                    Ok(page) => {
                        this.chat.older_loaded(channel, page, PAGE_SIZE as usize);
                        if this.current == Some(channel) {
                            this.sync_rows();
                        }
                    }
                    Err(err) => {
                        this.notify_error(format!("Couldn't load older messages: {err}"), cx)
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Bring the list in line with the current channel's messages, touching
    /// only the rows that changed so the scroll position stays put.
    fn sync_rows(&mut self) {
        let mut rows = vec![Row::Header];
        if let Some(log) = self.current.and_then(|id| self.chat.log(id)) {
            rows.extend(log.messages.iter().map(|m| Row::Message(m.id)));
            rows.extend(log.pending.iter().map(|p| Row::Pending(p.nonce.clone())));
        }
        if let Some((range, count)) = splice_between(&self.rows, &rows) {
            self.list.splice(range, count);
        }
        self.rows = rows;
    }

    // ── Actions ─────────────────────────────────────────────────────────

    fn select(&mut self, channel: ChannelId, cx: &mut Context<Self>) {
        if self.current == Some(channel) {
            return;
        }
        self.current = Some(channel);
        self.rows.clear();
        self.list.reset(0);
        if !self.chat.log(channel).is_some_and(|l| l.loaded) {
            self.load_latest(channel, cx);
        }
        self.sync_rows();
        cx.notify();
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(channel) = self.current else { return };
        let text = self.composer.read(cx).value().trim().to_string();
        if text.is_empty() {
            return;
        }
        if text.chars().count() > MESSAGE_MAX {
            self.notify_error(
                format!("Messages can be at most {MESSAGE_MAX} characters."),
                cx,
            );
            return;
        }
        self.composer
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.last_typing_sent = None;

        let nonce = new_nonce();
        self.chat.add_pending(channel, nonce.clone(), text.clone());
        self.sync_rows();
        self.list
            .scroll_to_reveal_item(self.rows.len().saturating_sub(1));
        cx.notify();

        let api = self.api.clone();
        let request = {
            let nonce = nonce.clone();
            on_tokio(
                cx,
                async move { api.send_message(channel, &text, &nonce).await },
            )
        };
        cx.spawn(async move |this, cx| {
            let result = request.await.map_err(|e| e.to_string());
            let _ = this.update(cx, |this, cx| {
                this.chat.send_finished(channel, &nonce, result);
                if this.current == Some(channel) {
                    this.sync_rows();
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn maybe_send_typing(&mut self, cx: &mut Context<Self>) {
        let (Some(channel), Some(gateway)) = (self.current, &self.gateway) else {
            return;
        };
        if self.composer.read(cx).value().trim().is_empty() {
            return;
        }
        let due = self
            .last_typing_sent
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(3));
        if due {
            gateway.send(ClientEvent::Typing {
                channel_id: channel,
            });
            self.last_typing_sent = Some(Instant::now());
        }
    }

    fn delete(&mut self, id: MessageId, cx: &mut Context<Self>) {
        let api = self.api.clone();
        let request = on_tokio(cx, async move { api.delete_message(id).await });
        cx.spawn(async move |this, cx| {
            if let Err(err) = request.await {
                let _ = this.update(cx, |this, cx| {
                    this.notify_error(format!("Couldn't delete: {err}"), cx)
                });
            }
        })
        .detach();
    }

    fn create_invite(&mut self, cx: &mut Context<Self>) {
        let api = self.api.clone();
        let request = on_tokio(cx, async move { api.create_invite().await });
        cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(invite) => {
                    cx.write_to_clipboard(ClipboardItem::new_string(invite.code.clone()));
                    this.notify(
                        Notification::success(format!(
                            "Invite code {} copied. It works once, for 7 days.",
                            invite.code
                        )),
                        cx,
                    );
                }
                Err(err) => this.notify_error(format!("Couldn't create an invite: {err}"), cx),
            });
        })
        .detach();
    }

    fn start_new_channel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("new-channel"));
        cx.subscribe_in(
            &input,
            window,
            |this, input, event: &InputEvent, _, cx| match event {
                InputEvent::PressEnter { .. } => {
                    let name = input.read(cx).value().trim().to_string();
                    this.new_channel = None;
                    if !name.is_empty() {
                        this.create_channel(name, cx);
                    }
                    cx.notify();
                }
                InputEvent::Blur => {
                    this.new_channel = None;
                    cx.notify();
                }
                _ => {}
            },
        )
        .detach();
        input.update(cx, |input, cx| input.focus(window, cx));
        self.new_channel = Some(input);
        cx.notify();
    }

    fn create_channel(&mut self, name: String, cx: &mut Context<Self>) {
        let api = self.api.clone();
        let request = on_tokio(cx, async move {
            api.create_channel(&name, ChannelKind::Text).await
        });
        cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(channel) => this.select(channel.id, cx),
                Err(err) => this.notify_error(format!("Couldn't create the channel: {err}"), cx),
            });
        })
        .detach();
    }

    fn sign_out(&mut self, cx: &mut Context<Self>) {
        let api = self.api.clone();
        // Tell the server, but don't wait for it.
        cx.global::<super::Globals>().runtime.spawn(async move {
            let _ = api.logout().await;
        });
        self.sign_out_locally(cx);
        cx.emit(ChatEvent::SignedOut { notice: None });
    }

    /// Forget the token but remember the server and name for next time.
    fn sign_out_locally(&mut self, cx: &mut Context<Self>) {
        self.voice.forget_call();
        self.gateway = None;
        if let Some(mut saved) = saved_session(cx) {
            saved.token = None;
            save_session(cx, &saved);
        } else if let Some(me) = &self.chat.me {
            save_session(
                cx,
                &SavedSession {
                    server: self.api.base().to_owned(),
                    username: me.username.clone(),
                    token: None,
                },
            );
        }
    }

    fn notify(&self, note: Notification, cx: &mut Context<Self>) {
        let note = note.autohide(true);
        // Notifications live on the window; find ours.
        if let Some(window) = cx.active_window() {
            let _ = window.update(cx, |_, window, cx| window.push_notification(note, cx));
        }
    }

    fn notify_error(&self, message: String, cx: &mut Context<Self>) {
        self.notify(Notification::error(message), cx);
    }

    fn typing_names(&self) -> Vec<String> {
        let Some(channel) = self.current else {
            return Vec::new();
        };
        self.chat
            .typing_in(channel, Instant::now())
            .into_iter()
            .map(|u| u.display_name.clone())
            .collect()
    }

    // ── Rendering ───────────────────────────────────────────────────────

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_admin = self.chat.me.as_ref().is_some_and(|me| me.role.is_admin());
        let channel_row = |channel: &nerve_proto::Channel, cx: &mut Context<Self>| {
            let id = channel.id;
            let selected = self.current == Some(id) && !self.shows_stream();
            div()
                .id(("channel", id as u64))
                .debug_selector(|| format!("channel-{id}"))
                .mx_2()
                .px_2()
                .py_1()
                .rounded_md()
                .flex()
                .items_center()
                .gap_2()
                .text_sm()
                .when(selected, |d| {
                    d.bg(palette::selected()).text_color(palette::text())
                })
                .when(!selected, |d| {
                    d.text_color(palette::muted())
                        .cursor_pointer()
                        .hover(|d| d.bg(palette::hover()).text_color(palette::text()))
                })
                .child(
                    div()
                        .w(px(18.))
                        .flex_none()
                        .text_center()
                        .text_color(palette::faint())
                        .child("#"),
                )
                .child(channel.name.clone())
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.hide_stream(cx);
                    this.select(id, cx);
                    this.composer
                        .update(cx, |input, cx| input.focus(window, cx));
                }))
        };
        let section = |title: &'static str| {
            div()
                .px_4()
                .pt_4()
                .pb_1()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette::faint())
                .child(title)
        };

        let text_channels: Vec<_> = self
            .chat
            .channels()
            .iter()
            .filter(|c| c.kind == ChannelKind::Text)
            .map(|c| channel_row(c, cx).into_any_element())
            .collect();
        let voice_channels: Vec<_> = self
            .chat
            .channels()
            .iter()
            .filter(|c| c.kind == ChannelKind::Voice)
            .map(|c| self.render_voice_channel(c, cx))
            .collect();

        div()
            .w(px(240.))
            .flex_none()
            .h_full()
            .bg(palette::sidebar())
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(48.))
                    .px_4()
                    .flex()
                    .items_center()
                    .border_b_1()
                    .border_color(palette::border())
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(self.server_name.clone()),
            )
            .child(
                div()
                    .id("channels")
                    .flex_1()
                    .overflow_y_scroll()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .pr_3()
                            .child(section("TEXT CHANNELS"))
                            .when(is_admin, |d| {
                                d.child(
                                    div()
                                        .id("new-channel")
                                        .ml_auto()
                                        .mt_3()
                                        .px_1()
                                        .rounded_sm()
                                        .text_color(palette::faint())
                                        .cursor_pointer()
                                        .hover(|d| d.text_color(palette::text()))
                                        .child("+")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.start_new_channel(window, cx)
                                        })),
                                )
                            }),
                    )
                    .children(text_channels)
                    .when_some(self.new_channel.clone(), |d, input| {
                        d.child(div().mx_2().mt_1().child(Input::new(&input).small()))
                    })
                    .child(section("VOICE CHANNELS"))
                    .children(voice_channels),
            )
            .children(self.render_voice_settings(cx))
            .children(self.render_share_panel(cx))
            .children(self.render_call(cx))
            .child(self.render_me(is_admin, cx))
    }

    fn render_me(&self, is_admin: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(me) = &self.chat.me else {
            return div().h(px(56.));
        };
        let (dot, status) = match &self.connection {
            Connection::Online => (palette::online(), "online".to_string()),
            Connection::Connecting { .. } => (palette::owner(), "connecting…".into()),
            Connection::Lost { .. } => (palette::danger(), "offline".into()),
        };
        div()
            .h(px(56.))
            .px_3()
            .flex()
            .items_center()
            .gap_2()
            .bg(palette::panel())
            .child(avatar(me.id, &me.display_name, 32.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .truncate()
                            .child(me.display_name.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_xs()
                            .text_color(palette::muted())
                            .child(div().size(px(7.)).rounded_full().bg(dot))
                            .child(status),
                    ),
            )
            .when(is_admin, |d| {
                d.child(
                    Button::new("invite")
                        .ghost()
                        .xsmall()
                        .label("Invite")
                        .tooltip("Create a one-time invite code and copy it")
                        .on_click(cx.listener(|this, _, _, cx| this.create_invite(cx))),
                )
            })
            .child(
                Button::new("sign-out")
                    .ghost()
                    .xsmall()
                    .label("Sign out")
                    .on_click(cx.listener(|this, _, _, cx| this.sign_out(cx))),
            )
    }

    fn render_row(
        &mut self,
        ix: usize,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(channel) = self.current else {
            return div().into_any_element();
        };
        let Some(row) = self.rows.get(ix).cloned() else {
            return div().into_any_element();
        };
        let log = self.chat.log(channel);
        match row {
            Row::Header => {
                let name = self
                    .chat
                    .channel(channel)
                    .map(|c| c.name.clone())
                    .unwrap_or_default();
                let older = log.is_some_and(|l| l.has_older);
                let loaded = log.is_some_and(|l| l.loaded);
                let content = if !loaded || older {
                    div()
                        .py_4()
                        .text_sm()
                        .text_color(palette::faint())
                        .child("Loading messages…")
                } else {
                    div()
                        .pt_8()
                        .pb_4()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_size(px(24.))
                                .font_weight(FontWeight::BOLD)
                                .child(format!("Welcome to #{name}")),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(palette::muted())
                                .child(format!("This is the start of #{name}.")),
                        )
                };
                div().px_4().child(content).into_any_element()
            }
            Row::Message(id) => {
                let Some(log) = log else {
                    return div().into_any_element();
                };
                let Ok(pos) = log.messages.binary_search_by_key(&id, |m| m.id) else {
                    return div().into_any_element();
                };
                let message = &log.messages[pos];
                let previous = pos.checked_sub(1).map(|p| &log.messages[p]);
                let grouped = continues(previous, message);
                let me = self.chat.me.as_ref();
                let can_delete =
                    me.is_some_and(|me| me.id == message.author_id || me.role.is_admin());
                self.message_row(message, grouped, can_delete, cx)
            }
            Row::Pending(nonce) => {
                let Some(pending) = log.and_then(|l| l.pending.iter().find(|p| p.nonce == nonce))
                else {
                    return div().into_any_element();
                };
                let failed = pending.error.clone();
                div()
                    .px_4()
                    .py_0p5()
                    .pl(px(16. + 40. + 12.))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .text_color(if failed.is_some() {
                                palette::danger()
                            } else {
                                palette::muted()
                            })
                            .child(pending.content.clone()),
                    )
                    .child(match failed {
                        None => div()
                            .text_xs()
                            .text_color(palette::faint())
                            .child("sending…"),
                        Some(error) => {
                            let nonce = nonce.clone();
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_xs()
                                .text_color(palette::danger())
                                .child(format!("Not sent: {error}"))
                                .child(
                                    div()
                                        .id(SharedString::from(format!("dismiss-{nonce}")))
                                        .text_color(palette::muted())
                                        .cursor_pointer()
                                        .hover(|d| d.text_color(palette::text()))
                                        .child("Dismiss")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.chat.dismiss_pending(channel, &nonce);
                                            this.sync_rows();
                                            cx.notify();
                                        })),
                                )
                        }
                    })
                    .into_any_element()
            }
        }
    }

    fn message_row(
        &self,
        message: &Message,
        grouped: bool,
        can_delete: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let author = self.chat.user(message.author_id);
        let name = author
            .map(|u| u.display_name.clone())
            .unwrap_or_else(|| "unknown".into());
        let name_color = match author.map(|u| u.role) {
            Some(Role::Owner) => palette::owner(),
            Some(Role::Admin) => palette::accent(),
            _ => palette::text(),
        };
        let id = message.id;
        let body = div()
            .flex()
            .flex_wrap()
            .items_end()
            .gap_1()
            .child(div().whitespace_normal().child(message.content.clone()))
            .when(message.edited_at.is_some(), |d| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(palette::faint())
                        .child("(edited)"),
                )
            });

        let actions = div()
            .absolute()
            .top_0()
            .right_4()
            .invisible()
            .group_hover("message", |s| s.visible())
            .when(can_delete, |d| {
                d.child(
                    Button::new(SharedString::from(format!("delete-{id}")))
                        .ghost()
                        .xsmall()
                        .label("Delete")
                        .on_click(cx.listener(move |this, _, _, cx| this.delete(id, cx))),
                )
            });

        let row = div()
            .id(("message", id as u64))
            .group("message")
            .relative()
            .px_4()
            .hover(|d| d.bg(palette::panel()))
            .flex()
            .gap_3();
        let row = if grouped {
            row.py_0p5()
                .child(
                    div()
                        .w(px(40.))
                        .flex_none()
                        .pt_0p5()
                        .text_xs()
                        .text_color(palette::faint())
                        .invisible()
                        .group_hover("message", |s| s.visible())
                        .child(short_time(message.created_at)),
                )
                .child(div().flex_1().min_w_0().child(body))
        } else {
            row.pt_3()
                .pb_0p5()
                .child(avatar(message.author_id, &name, 40.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .flex()
                                .items_baseline()
                                .gap_2()
                                .child(
                                    div()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(name_color)
                                        .child(name),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(palette::faint())
                                        .child(long_time(message.created_at)),
                                ),
                        )
                        .child(body),
                )
        };
        row.child(actions).into_any_element()
    }

    fn render_members(&self) -> impl IntoElement {
        let (online, offline) = self.chat.members();
        let entry = |user: &User, online: bool| {
            let name_color = match user.role {
                Role::Owner => palette::owner(),
                Role::Admin => palette::accent(),
                Role::Member => palette::text(),
            };
            div()
                .mx_2()
                .px_2()
                .py_1()
                .rounded_md()
                .flex()
                .items_center()
                .gap_2()
                .when(!online, |d| d.opacity(0.45))
                .child(
                    div()
                        .relative()
                        .child(avatar(user.id, &user.display_name, 28.))
                        .when(online, |d| {
                            d.child(
                                div()
                                    .absolute()
                                    .bottom(px(-1.))
                                    .right(px(-1.))
                                    .size(px(10.))
                                    .rounded_full()
                                    .border_2()
                                    .border_color(palette::sidebar())
                                    .bg(palette::online()),
                            )
                        }),
                )
                .child(
                    div()
                        .text_sm()
                        .truncate()
                        .text_color(name_color)
                        .child(user.display_name.clone()),
                )
        };
        let heading = |text: String| {
            div()
                .px_4()
                .pt_4()
                .pb_1()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette::faint())
                .child(text)
        };
        div()
            .id("members")
            .debug_selector(|| "members".into())
            .w(px(220.))
            .flex_none()
            .h_full()
            .bg(palette::sidebar())
            .overflow_y_scroll()
            .child(heading(format!("ONLINE — {}", online.len())))
            .children(online.iter().map(|u| entry(u, true)))
            .when(!offline.is_empty(), |d| {
                d.child(heading(format!("OFFLINE — {}", offline.len())))
                    .children(offline.iter().map(|u| entry(u, false)))
            })
    }

    fn render_banner(&self) -> Option<impl IntoElement> {
        let text = match &self.connection {
            Connection::Online => return None,
            Connection::Connecting { attempt: 1 } if self.chat.channels().is_empty() => {
                "Connecting…".to_string()
            }
            Connection::Connecting { .. } => "Reconnecting…".to_string(),
            Connection::Lost { reason, retry_at } => {
                let secs = retry_at.saturating_duration_since(Instant::now()).as_secs() + 1;
                format!("Connection lost ({reason}). Retrying in {secs} s…")
            }
        };
        Some(
            div()
                .px_4()
                .py_1()
                .text_sm()
                .bg(palette::danger().opacity(0.18))
                .text_color(palette::text())
                .child(text),
        )
    }
}

impl Render for ChatView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let channel_name = self
            .current
            .and_then(|id| self.chat.channel(id))
            .map(|c| c.name.clone())
            .unwrap_or_default();
        if self.placeholder_for != self.current {
            self.placeholder_for = self.current;
            let placeholder = format!("Message #{channel_name}");
            self.composer.update(cx, |input, cx| {
                input.set_placeholder(placeholder, window, cx)
            });
        }

        let typing = self.typing_names();
        self.shown_typing = typing.len();
        let typing_text = match typing.as_slice() {
            [] => String::new(),
            [one] => format!("{one} is typing…"),
            [a, b] => format!("{a} and {b} are typing…"),
            _ => "Several people are typing…".into(),
        };

        // A stream takes the place of the text channel and the member list.
        let shows_stream = self.shows_stream();
        if self.stream_shown != shows_stream {
            self.stream_shown = shows_stream;
            if shows_stream {
                window.focus(&self.stream_focus);
            } else {
                self.composer
                    .update(cx, |input, cx| input.focus(window, cx));
            }
        }
        if shows_stream && let Some(stream) = self.render_stream(cx) {
            let stream = div()
                .debug_selector(|| "stream".into())
                .flex_1()
                .min_w_0()
                .h_full()
                .child(stream);
            return self
                .with_voice_keys(div().track_focus(&self.stream_focus), cx)
                .size_full()
                .flex()
                .when(!self.theater(), |d| d.child(self.render_sidebar(cx)))
                .child(stream)
                .into_any_element();
        }

        let messages = list(
            self.list.clone(),
            cx.processor(|this, ix, window, cx| this.render_row(ix, window, cx)),
        )
        .size_full();

        let center = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(48.))
                    .flex_none()
                    .px_4()
                    .flex()
                    .items_center()
                    .gap_2()
                    .border_b_1()
                    .border_color(palette::border())
                    .child(div().text_color(palette::faint()).child("#"))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(channel_name)),
            )
            .children(self.render_banner())
            .children(self.render_hidden_stream(cx))
            .child(div().flex_1().min_h_0().child(messages))
            .child(
                div()
                    .px_4()
                    .pb_1()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .debug_selector(|| "composer".into())
                            .key_context("Composer")
                            .on_action(
                                cx.listener(|this, _: &Send, window, cx| this.send(window, cx)),
                            )
                            .child(Input::new(&self.composer)),
                    )
                    .child(
                        div()
                            .h(px(20.))
                            .text_xs()
                            .text_color(palette::muted())
                            .child(typing_text),
                    ),
            );

        self.with_voice_keys(div(), cx)
            .size_full()
            .flex()
            .child(self.render_sidebar(cx))
            .child(center)
            .child(self.render_members())
            .into_any_element()
    }
}

fn local(ms: i64) -> chrono::DateTime<Local> {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .unwrap_or_else(Local::now)
}

fn short_time(ms: i64) -> String {
    local(ms).format("%H:%M").to_string()
}

/// "Today at 14:03", "Yesterday at 09:10" or "27.11.2026 14:03".
fn long_time(ms: i64) -> String {
    let at = local(ms);
    let today = Local::now().date_naive();
    match (today - at.date_naive()).num_days() {
        0 => format!("Today at {}", at.format("%H:%M")),
        1 => format!("Yesterday at {}", at.format("%H:%M")),
        _ => at.format("%d.%m.%Y %H:%M").to_string(),
    }
}
