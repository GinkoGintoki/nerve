//! The main screen: channels on the left; on the right the voice channel
//! you're in, with the messages of a text channel below it. A watched stream
//! takes the whole window, with the messages next to it.

mod channels;
mod people;
mod pictures;
mod profile;
mod scene;
mod sidebar;
mod stream;
#[cfg(test)]
mod tests;
mod update;
mod voice;

use std::time::{Duration, Instant};

use chrono::{Local, TimeZone};
use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, App, AppContext, ClipboardItem, Context, Div, Entity, EventEmitter, FocusHandle,
    FontWeight, HighlightStyle, InteractiveElement, IntoElement, ListAlignment, ListState,
    MouseButton, MouseDownEvent, ParentElement, Render, SharedString, StatefulInteractiveElement,
    Styled, StyledText, Window, div, list, px,
};
use gpui_component::WindowExt;
use gpui_component::input::{Input, InputEvent, InputState, Paste};
use gpui_component::notification::Notification;
use nerve_app::client::{Api, Gateway, GatewayUpdate, PAGE_SIZE, Page};
use nerve_app::config::SavedSession;
use nerve_app::outgoing::Outgoing;
use nerve_app::state::{Change, Chat, continues, splice_between};
use nerve_proto::{
    ChannelId, ChannelKind, ClientEvent, MESSAGE_MAX, Message, MessageId, ServerEvent, User, UserId,
};

use super::art::{self, avatar, fade};
use super::widgets::{Look, remark, round_button};
use super::{frame, on_tokio, palette, save_session, saved_session};
use people::name_color;

gpui::actions!(chat, [Send]);

pub enum ChatEvent {
    SignedOut {
        notice: Option<SharedString>,
    },
    /// They'd like Nerve installed on this computer after all.
    Install,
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

/// What can open over the page; one at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Panel {
    /// How you're heard.
    Audio,
    /// What to share.
    Share,
    /// Everyone on the server.
    People,
    /// How loud this person is for you.
    Volume(UserId),
    /// Your own picture.
    Profile,
    /// What can be done with this channel.
    Channel(ChannelId),
}

/// Where a panel goes, from the edges of the window.
#[derive(Debug, Clone, Copy)]
struct Place {
    right: f32,
    top: Option<f32>,
    bottom: Option<f32>,
    most_height: f32,
}

impl Place {
    fn put(self, panel: Div) -> Div {
        panel
            .absolute()
            .right(px(self.right))
            .when_some(self.top, |d, top| d.top(px(top)))
            .when_some(self.bottom, |d, bottom| d.bottom(px(bottom)))
            .max_h(px(self.most_height))
    }
}

pub struct ChatView {
    api: Api,
    gateway: Option<Gateway>,
    chat: Chat,
    connection: Connection,
    server_name: SharedString,
    /// The remembered name, shown until the server has answered.
    remembered: SharedString,
    current: Option<ChannelId>,
    rows: Vec<Row>,
    list: ListState,
    composer: Entity<InputState>,
    /// What the composer says while it's empty.
    placeholder: String,
    /// A new channel, or one that gets another name.
    naming: Option<channels::Naming>,
    channel_menu: Option<channels::ChannelMenu>,
    loading_older: bool,
    last_typing_sent: Option<Instant>,
    shown_typing: usize,
    voice: voice::VoiceUi,
    /// Has the keyboard while there's no composer (a stream takes its
    /// place), so the push-to-talk key still works.
    stream_focus: FocusHandle,
    /// Whether the composer was there when last drawn.
    composer_shown: bool,
    /// The user works in this window, not in another program.
    in_front: bool,
    /// The list of everyone is open.
    people_open: bool,
    /// The panel that a press of the mouse just closed. If that press was on
    /// the panel's own button, the click must not open it again.
    clicked_away: Option<(Panel, Instant)>,
    update: update::UpdateUi,
    profile: profile::ProfileUi,
    pictures: pictures::PicturesUi,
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
            remembered: saved_session(cx)
                .map_or_else(String::new, |s| s.username)
                .into(),
            current: None,
            rows: Vec::new(),
            list,
            composer,
            placeholder: String::new(),
            naming: None,
            channel_menu: None,
            loading_older: false,
            last_typing_sent: None,
            shown_typing: 0,
            voice: voice::VoiceUi::new(cx),
            stream_focus: cx.focus_handle(),
            composer_shown: true,
            in_front: window.is_window_active(),
            people_open: false,
            clicked_away: None,
            update: update::UpdateUi::default(),
            profile: profile::ProfileUi::default(),
            pictures: pictures::PicturesUi::default(),
        };
        art::forget_photos();
        view.connect(cx);
        cx.observe_window_activation(window, |this, window, cx| {
            this.in_front = window.is_window_active();
            // Animations stand still in the background, and go on now.
            cx.notify();
        })
        .detach();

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
                    this.look_for_update_if_due(cx);
                    let typing = this.typing_names().len();
                    if this.pictures.tidy(Instant::now())
                        || typing != this.shown_typing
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
            GatewayUpdate::Unknown(_) => {
                // Usually the first start of a version that encrypts. The
                // saved token stays: it wasn't refused, and wasn't sent.
                self.voice.forget_call();
                self.gateway = None;
                cx.emit(ChatEvent::SignedOut {
                    notice: Some("Connections are encrypted now. Please sign in once more.".into()),
                });
                return;
            }
            GatewayUpdate::Event(event) if matches!(*event, ServerEvent::AppReleased { .. }) => {
                self.look_for_update_soon();
            }
            GatewayUpdate::Event(event) => match self.apply_event(*event, cx) {
                Change::Everything => {
                    self.connection = Connection::Online;
                    self.look_for_update_soon();
                    self.voice_gateway_back(cx);
                    self.pictures.retry();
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
                    let gone = |id| self.chat.channel(id).is_none();
                    if self.current.is_some_and(gone) {
                        match self.chat.first_text_channel() {
                            Some(first) => self.select(first, cx),
                            None => {
                                self.current = None;
                                self.sync_rows();
                            }
                        }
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
        if text.is_empty() && !self.pictures.any_chosen() {
            return;
        }
        if text.chars().count() > MESSAGE_MAX {
            self.notify_error(
                format!("Messages can be at most {MESSAGE_MAX} characters."),
                cx,
            );
            return;
        }
        let Some(pictures) = self.take_chosen() else {
            return;
        };
        self.composer
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.write_on(window, cx);
        self.last_typing_sent = None;

        let message = Outgoing::new(channel, text.clone(), pictures);
        self.chat.add_pending(channel, message.nonce.clone(), text);
        self.start_sending(message, cx);
        self.sync_rows();
        self.list
            .scroll_to_reveal_item(self.rows.len().saturating_sub(1));
        cx.notify();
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
        let request = on_tokio(cx, async move { api.invite_text().await });
        cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(invite) => {
                    cx.write_to_clipboard(ClipboardItem::new_string(invite.clone()));
                    this.notify(
                        Notification::success(format!(
                            "Invite code {invite} copied. It works once, for 7 days."
                        )),
                        cx,
                    );
                }
                Err(err) => this.notify_error(format!("Couldn't create an invite: {err}"), cx),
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
                    identity: self.api.identity().cloned(),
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

    // ── Panels ──────────────────────────────────────────────────────────

    fn is_open(&self, panel: Panel) -> bool {
        match panel {
            Panel::Audio => self.voice.panel.is_some(),
            Panel::Share => self.voice.share_panel.is_some(),
            Panel::People => self.people_open,
            Panel::Volume(id) => self.voice.volume.as_ref().is_some_and(|(u, _)| *u == id),
            Panel::Profile => self.profile.open,
            Panel::Channel(id) => self.channel_menu.as_ref().is_some_and(|m| m.channel == id),
        }
    }

    /// Returns whether one was open.
    fn close_panels(&mut self) -> bool {
        let open = [
            self.voice.panel.take().is_some(),
            self.voice.share_panel.take().is_some(),
            self.voice.volume.take().is_some(),
            std::mem::take(&mut self.people_open),
            std::mem::take(&mut self.profile.open),
            self.channel_menu.take().is_some(),
        ];
        open.contains(&true)
    }

    fn toggle_panel(&mut self, panel: Panel, cx: &mut Context<Self>) {
        let was_open = self.is_open(panel)
            || self.clicked_away.take().is_some_and(|(closed, at)| {
                closed == panel && at.elapsed() < Duration::from_millis(500)
            });
        self.close_panels();
        if !was_open {
            match panel {
                Panel::Audio => self.open_audio_panel(cx),
                Panel::Share => self.open_share_panel(),
                Panel::People => self.people_open = true,
                Panel::Volume(user) => self.open_volume(user, cx),
                Panel::Profile => self.profile.open = true,
                // Only a right click tells where.
                Panel::Channel(_) => {}
            }
        }
        cx.notify();
    }

    /// Clicking next to a panel closes it.
    fn click_outside(
        &self,
        panel: Panel,
        cx: &mut Context<Self>,
    ) -> impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static {
        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
            if event.button == MouseButton::Left && this.is_open(panel) {
                this.close_panels();
                this.clicked_away = Some((panel, Instant::now()));
                cx.notify();
            }
        })
    }

    fn panel_title(
        &self,
        title: SharedString,
        panel: Panel,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        div()
            .flex_none()
            .pr(px(10.))
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_size(px(18.))
                    .font_weight(FontWeight::EXTRA_BOLD)
                    .text_color(gpui::white())
                    .child(title),
            )
            .child(
                round_button("close-panel", "close", "Close", Look::Plain, 36.)
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_panel(panel, cx))),
            )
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

    fn render_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(channel) = self.current else {
            return div().into_any_element();
        };
        let Some(row) = self.rows.get(ix).cloned() else {
            return div().into_any_element();
        };
        let log = self.chat.log(channel);
        let narrow = self.shows_stream();
        let side = if narrow { 18. } else { 26. };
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
                        .py(px(16.))
                        .text_color(palette::muted())
                        .child("Loading messages…")
                } else {
                    div()
                        .pt(px(28.))
                        .pb(px(12.))
                        .child(
                            div()
                                .text_size(px(if narrow { 20. } else { 24. }))
                                .font_weight(FontWeight::EXTRA_BOLD)
                                .text_color(gpui::white())
                                .child(format!("Welcome to #{name}")),
                        )
                        .child(
                            div()
                                .text_color(palette::muted())
                                .child(format!("This is the start of #{name}.")),
                        )
                };
                div()
                    .w_full()
                    .px(px(side))
                    .child(content)
                    .into_any_element()
            }
            Row::Message(id) => {
                let Some(log) = log else {
                    return div().into_any_element();
                };
                let Ok(pos) = log.messages.binary_search_by_key(&id, |m| m.id) else {
                    return div().into_any_element();
                };
                let message = log.messages[pos].clone();
                let previous = pos.checked_sub(1).map(|p| &log.messages[p]);
                let grouped = continues(previous, &message);
                let me = self.chat.me.as_ref();
                let can_delete =
                    me.is_some_and(|me| me.id == message.author_id || me.role.is_admin());
                let pictures = self.render_pictures(&message.pictures, narrow, window, cx);
                self.message_row(&message, pictures, grouped, can_delete, narrow, cx)
            }
            Row::Pending(nonce) => {
                let Some(pending) = log.and_then(|l| l.pending.iter().find(|p| p.nonce == nonce))
                else {
                    return div().into_any_element();
                };
                let failed = pending.error.clone();
                let color = if failed.is_some() {
                    palette::danger()
                } else {
                    palette::muted()
                };
                let button = |name: &'static str, label: &'static str| {
                    div()
                        .id(SharedString::from(format!("{name}-{nonce}")))
                        .debug_selector(move || name.into())
                        .flex_none()
                        .h(px(28.))
                        .px(px(12.))
                        .rounded_full()
                        .bg(palette::field())
                        .flex()
                        .items_center()
                        .font_weight(FontWeight::BOLD)
                        .text_color(palette::text())
                        .cursor_pointer()
                        .hover(|d| d.bg(palette::chosen()))
                        .child(label)
                };
                let (again, away) = (nonce.clone(), nonce.clone());
                let dismiss = cx.listener(move |this, _, _, cx| this.call_off(channel, &away, cx));
                let line = div().flex().flex_wrap().items_center().gap(px(10.));
                let note = match (failed, self.percent_of(&nonce)) {
                    (None, None) => div().child("sending…"),
                    (None, Some(percent)) => line
                        .py(px(4.))
                        .child(pictures::progress_line(percent))
                        .child(format!("sending… {percent}%"))
                        .child(button("cancel", "Cancel").on_click(dismiss)),
                    (Some(error), _) => line
                        .child(format!("Not sent: {error}"))
                        .child(button("try-again", "Try again").on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.try_again(channel, again.clone(), cx);
                            },
                        )))
                        .child(button("dismiss", "Dismiss").on_click(dismiss)),
                };
                let text = pending.content.clone();
                let pictures = self.render_sending(&nonce, narrow);
                let (avatar, gap) = avatar_and_gap(narrow);
                div()
                    .w_full()
                    .py(px(2.))
                    .pl(px(side + avatar + gap))
                    .pr(px(side))
                    .text_color(color)
                    .when(!text.is_empty(), |d| {
                        d.child(div().whitespace_normal().child(text))
                    })
                    .children(pictures)
                    .child(note.text_size(px(13.)))
                    .into_any_element()
            }
        }
    }

    fn message_row(
        &self,
        message: &Message,
        pictures: Option<Div>,
        grouped: bool,
        can_delete: bool,
        narrow: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let author = self.chat.user(message.author_id);
        let name = author
            .map(|u| u.display_name.clone())
            .unwrap_or_else(|| "unknown".into());
        let id = message.id;
        let small = |text: String| {
            div()
                .flex_none()
                .text_size(px(13.))
                .text_color(palette::muted())
                .child(text)
        };
        let mut text = message.content.clone();
        let written = text.len();
        if message.edited_at.is_some() {
            text.push_str("  (edited)");
        }
        let edited = HighlightStyle::color(palette::muted());
        let shown = !text.is_empty();
        let text = div()
            .debug_selector(|| format!("text-{id}"))
            .max_w(px(820.))
            .whitespace_normal()
            .child(StyledText::new(text.clone()).with_highlights([(written..text.len(), edited)]));
        let body = div().when(shown, |d| d.child(text)).children(pictures);

        let delete = can_delete.then(|| {
            div()
                .absolute()
                .top(px(2.))
                .right(px(16.))
                .invisible()
                .group_hover("message", |s| s.visible())
                .child(
                    div()
                        .id(SharedString::from(format!("delete-{id}")))
                        .debug_selector(|| format!("delete-{id}"))
                        .h(px(28.))
                        .px(px(12.))
                        .rounded_full()
                        .bg(palette::chosen())
                        .flex()
                        .items_center()
                        .text_size(px(13.))
                        .font_weight(FontWeight::BOLD)
                        .cursor_pointer()
                        .hover(|d| d.bg(palette::leave()).text_color(gpui::white()))
                        .child("Delete")
                        .on_click(cx.listener(move |this, _, _, cx| this.delete(id, cx))),
                )
        });

        let (size, gap) = avatar_and_gap(narrow);
        let row = div()
            .id(("message", id as u64))
            .debug_selector(|| format!("message-{id}"))
            .group("message")
            .relative()
            // The list takes rows as wide as they want to be.
            .w_full()
            .px(px(if narrow { 18. } else { 26. }))
            .hover(|d| d.bg(palette::card().opacity(0.6)))
            .flex()
            .gap(px(gap));
        let row = if grouped {
            row.py(px(2.))
                .child(
                    div()
                        .w(px(size))
                        .flex_none()
                        .pt(px(3.))
                        .invisible()
                        .group_hover("message", |s| s.visible())
                        .child(
                            small(short_time(message.created_at)).text_size(px(if narrow {
                                11.
                            } else {
                                12.
                            })),
                        ),
                )
                .child(div().flex_1().min_w_0().child(body))
        } else {
            let time = if narrow {
                short_time(message.created_at)
            } else {
                long_time(message.created_at)
            };
            row.pt(px(12.))
                .pb(px(2.))
                .child(avatar(message.author_id, size))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .flex()
                                .items_baseline()
                                .gap(px(9.))
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .font_weight(FontWeight::EXTRA_BOLD)
                                        .text_color(name_color(author.map(|u| u.role)))
                                        .child(name),
                                )
                                .child(small(time)),
                        )
                        .child(body),
                )
        };
        row.children(delete).into_any_element()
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
                // The reason can be long, and be cut off.
                if self.chat.me.is_some() {
                    format!("Connection lost. Retrying in {secs} s… ({reason})")
                } else {
                    // Since the start: maybe it's the wrong server.
                    let base = self.api.base();
                    let server = base.split_once("://").map_or(base, |(_, rest)| rest);
                    format!("Can't reach {server}. Retrying in {secs} s… ({reason})")
                }
            }
        };
        Some(
            div()
                .debug_selector(|| "banner".into())
                .flex_none()
                .h(px(BANNER - 8.))
                .mx(px(16.))
                .mb(px(8.))
                .px(px(16.))
                .rounded(px(13.))
                .bg(palette::alarm())
                .text_color(palette::danger())
                .text_size(px(14.))
                .font_weight(FontWeight::BOLD)
                .flex()
                .items_center()
                .child(div().min_w_0().truncate().child(text)),
        )
    }

    /// Above the messages when you're in no voice channel.
    fn render_no_call(&self, window: &Window) -> Div {
        div()
            .debug_selector(|| "no-call-bar".into())
            .flex_none()
            .h(px(NO_CALL))
            .pl(px(26.))
            .pr(px(10.))
            .flex()
            .items_center()
            .child(
                frame::moves_window("no-call")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .child(
                        remark("You're not in voice. Pick a channel on the left to join")
                            .text_size(px(14.)),
                    ),
            )
            .children(frame::buttons(window))
    }

    /// The text channel: messages and the field to write in. `narrow` is
    /// next to a stream.
    fn render_text_channel(
        &self,
        narrow: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name = self
            .current
            .and_then(|id| self.chat.channel(id))
            .map(|c| format!("# {}", c.name))
            .unwrap_or_default();
        let typing = self.typing_names();
        let typing = match typing.as_slice() {
            [] => String::new(),
            [one] => format!("{one} is typing…"),
            [a, b] => format!("{a} and {b} are typing…"),
            _ => "Several people are typing…".into(),
        };
        let typing = div()
            .debug_selector(|| "typing".into())
            .min_w_0()
            .truncate()
            .text_size(px(14.))
            .text_color(palette::muted())
            .child(typing);
        let title = div()
            .flex_none()
            .max_w(px(320.))
            .truncate()
            .text_size(px(if narrow { 17. } else { 18. }))
            .font_weight(FontWeight::EXTRA_BOLD)
            .text_color(gpui::white())
            .child(name);

        let header = div().flex_none().h(px(48.)).flex().items_center();
        let (header, typing_below) = if narrow {
            let header = header
                .h(px(54.))
                .pl(px(20.))
                .pr(px(6.))
                .child(div().flex_1().min_w_0().flex().child(title.flex_shrink()))
                .child(
                    round_button("hide-chat", "hide", "Hide chat", Look::Plain, 40.)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_chat(cx))),
                );
            (header, Some(typing.h(px(22.)).px(px(20.))))
        } else {
            let header = header
                .pl(px(26.))
                .pr(px(16.))
                .gap(px(10.))
                .child(title)
                .child(div().flex_1().min_w_0().child(typing))
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .child(self.render_bell(cx))
                        .child(self.render_people_button(cx)),
                );
            (header, None)
        };

        let messages = list(
            self.list.clone(),
            cx.processor(|this, ix, window, cx| this.render_row(ix, window, cx)),
        )
        .size_full();
        let line = div()
            .flex()
            .items_end()
            .gap(px(6.))
            .child(
                round_button("add-pictures", "picture", "Add pictures", Look::Plain, 40.)
                    .on_click(cx.listener(|this, _, window, cx| this.choose_pictures(window, cx))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .min_h(px(40.))
                    .flex()
                    .items_center()
                    .child(Input::new(&self.composer).appearance(false)),
            )
            .child(
                round_button("send", "send", "Send", Look::Accent, 40.)
                    .on_click(cx.listener(|this, _, window, cx| this.send(window, cx))),
            );
        let composer = div()
            .debug_selector(|| "composer".into())
            .key_context("Composer")
            .on_action(cx.listener(|this, _: &Send, window, cx| this.send(window, cx)))
            // Before the field takes it: it only knows text.
            .capture_action(cx.listener(|this, _: &Paste, window, cx| {
                if this.paste_pictures(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .p(px(6.))
            .rounded(px(18.))
            .bg(palette::field())
            .children(self.render_chosen(window, cx))
            .child(line);

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(messages)
                    .when(!narrow, |d| d.child(fade(palette::bg(), 24., true))),
            )
            .children(typing_below)
            .child(
                div()
                    .flex_none()
                    .px(px(if narrow { 10. } else { 16. }))
                    .pt(px(6.))
                    .pb(px(if narrow { 10. } else { 14. }))
                    .child(composer),
            )
            .into_any_element()
    }

    fn render_panels(
        &self,
        place: Place,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let panels = [
            self.render_voice_settings(place, cx),
            self.render_share_panel(place, window, cx),
        ];
        panels.into_iter().flatten().collect()
    }

    /// A click next to the message field takes the keyboard away from it.
    fn write_on(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.composer_shown {
            self.composer
                .update(cx, |input, cx| input.focus(window, cx));
        }
    }

    /// Give the keyboard to the composer, or to the stream while there's
    /// none: without anything focused, the push-to-talk key isn't seen.
    fn move_keyboard(&mut self, composer: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.composer_shown == composer {
            return;
        }
        self.composer_shown = composer;
        if composer {
            self.composer
                .update(cx, |input, cx| input.focus(window, cx));
        } else {
            window.focus(&self.stream_focus);
        }
    }
}

/// The bar above the messages when you're in no voice channel.
const NO_CALL: f32 = 52.;
/// "Connection lost", with the space around it.
const BANNER: f32 = 48.;

/// The size of avatars next to messages.
fn avatar_and_gap(narrow: bool) -> (f32, f32) {
    if narrow { (32., 11.) } else { (40., 14.) }
}

impl Render for ChatView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let placeholder = match self.current.and_then(|id| self.chat.channel(id)) {
            Some(channel) => format!("Message #{}", channel.name),
            None => "No channel to write in".into(),
        };
        if self.placeholder != placeholder {
            self.placeholder = placeholder.clone();
            self.composer.update(cx, |input, cx| {
                input.set_placeholder(placeholder, window, cx)
            });
        }
        self.shown_typing = self.typing_names().len();
        self.check_theater(window, cx);
        self.pictures.drop_outdated(window);
        self.picture_deleted(window, cx);

        let size = window.viewport_size();
        let (width, height) = (f32::from(size.width), f32::from(size.height));
        let shows_stream = self.shows_stream();
        let theater = self.theater();
        let chat_shown = !shows_stream || !theater && self.chat_beside_stream(width);
        self.voice.unseen &= !chat_shown;
        self.move_keyboard(chat_shown, window, cx);
        let root = self
            .with_voice_keys(div().track_focus(&self.stream_focus), cx)
            .relative()
            .size_full();
        let viewer = self.render_viewer(window, cx);
        let drop_here = chat_shown && viewer.is_none();
        let drop_here = drop_here.then(|| self.render_drop_here(cx));

        if shows_stream {
            let page = if theater {
                self.render_theater(cx)
            } else {
                let chat = chat_shown.then(|| self.render_text_channel(true, window, cx));
                self.render_stream(chat, window, cx)
            };
            let place = self.place_over_stream(chat_shown, height);
            return root
                .children(page)
                .children(self.render_panels(place, window, cx))
                .children(viewer)
                .children(drop_here);
        }

        let scene = self.scene(window);
        let top = scene.map_or(NO_CALL, |scene| scene.height);
        let banner = self.render_banner();
        let place = Place {
            right: 24.,
            top: Some(top - 14.),
            bottom: None,
            most_height: height - top,
        };
        let list_top = top + 46. + if banner.is_some() { BANNER } else { 0. };
        let people = Place {
            right: 16.,
            top: Some(list_top),
            bottom: None,
            most_height: height - list_top - 12.,
        };
        let above = match scene {
            Some(scene) => self.render_scene(scene, window, cx),
            None => Some(self.render_no_call(window).into_any_element()),
        };
        let page = div()
            .size_full()
            .flex()
            .child(self.render_sidebar(cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .children(above)
                    .children(banner)
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .child(self.render_text_channel(false, window, cx)),
                    ),
            );
        root.child(page)
            .children(self.render_panels(place, window, cx))
            .children(self.render_profile(cx))
            .children(self.render_channel_menu(cx))
            .when(self.people_open, |d| {
                d.child(self.render_people(people, cx))
            })
            .children(viewer)
            .children(drop_here)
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
