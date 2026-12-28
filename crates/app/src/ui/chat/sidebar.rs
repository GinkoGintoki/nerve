//! The left side: voice channels with whoever is in them, text channels, you.

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, MouseButton, ParentElement,
    Stateful, StatefulInteractiveElement, Styled, div, px,
};
use nerve_app::state::InVoice;
use nerve_proto::{Channel, ChannelKind};

use super::super::art::{avatar, icon};
use super::super::widgets::{Look, round_button, small_heading, tip_on};
use super::super::{frame, palette};
use super::channels::Named;
use super::{ChatView, Connection, Panel};

pub const WIDTH: f32 = 268.;

/// With more people than this in a channel, the last ones become a number.
const MOST_AVATARS: usize = 4;

/// How many avatars to show for `people`, and the number of those left out.
fn shown_and_left_out(people: usize) -> (usize, usize) {
    if people <= MOST_AVATARS {
        (people, 0)
    } else {
        (MOST_AVATARS - 1, people - (MOST_AVATARS - 1))
    }
}

/// "Daniyar (shares Screen 1), Lera (muted), Sonya".
fn names(people: &[InVoice]) -> String {
    let name = |p: &InVoice| {
        let mut notes = Vec::new();
        if let Some(stream) = &p.state.stream {
            notes.push(format!("shares {}", stream.title));
        }
        if p.state.deafened {
            notes.push("deafened".into());
        } else if p.state.muted {
            notes.push("muted".into());
        }
        let name = &p.user.display_name;
        if notes.is_empty() {
            name.clone()
        } else {
            format!("{name} ({})", notes.join(", "))
        }
    };
    people.iter().map(name).collect::<Vec<_>>().join(", ")
}

impl ChatView {
    pub(super) fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let is_admin = self.is_admin();
        let of_kind = |kind: ChannelKind| {
            let channels = self.chat.channels().iter();
            channels.filter(move |c| c.kind == kind)
        };
        let voice: Vec<_> = of_kind(ChannelKind::Voice)
            .map(|c| self.render_voice_channel(c, cx))
            .collect();
        let text: Vec<_> = of_kind(ChannelKind::Text)
            .map(|c| self.render_text_channel_row(c, cx))
            .collect();
        let heading = |text, button, tip, kind, cx: &mut Context<Self>| {
            small_heading(text)
                .flex_none()
                .h(px(32.))
                .pl(px(14.))
                .flex()
                .items_center()
                .justify_between()
                .when(is_admin, |d| {
                    let button = round_button(button, "plus", tip, Look::Plain, 32.);
                    d.child(button.on_click(cx.listener(move |this, _, window, cx| {
                        this.start_naming(Named::New(kind), window, cx)
                    })))
                })
        };
        let new_voice = heading(
            "Voice",
            "new-voice-channel",
            "New voice channel",
            ChannelKind::Voice,
            cx,
        );
        let new_text = heading(
            "Text",
            "new-channel",
            "New text channel",
            ChannelKind::Text,
            cx,
        );

        div()
            .w(px(WIDTH))
            .flex_none()
            .h_full()
            .bg(palette::sidebar())
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_none()
                    .pt(px(10.))
                    .px(px(12.))
                    .flex()
                    .items_center()
                    .child(
                        frame::moves_window("server-name")
                            .flex_1()
                            .min_w_0()
                            .h(px(44.))
                            .pl(px(8. + frame::LEFT_OF_TOP_ROW))
                            .flex()
                            .items_center()
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(20.))
                                    .font_weight(FontWeight::EXTRA_BOLD)
                                    .text_color(gpui::white())
                                    .child(self.server_name.clone()),
                            ),
                    )
                    .when(is_admin, |d| {
                        let tip = "Create a one-time invite code and copy it";
                        d.child(
                            round_button("invite", "invite", tip, Look::Plain, 42.)
                                .on_click(cx.listener(|this, _, _, cx| this.create_invite(cx))),
                        )
                    }),
            )
            .child(
                div()
                    .id("channels")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(px(12.))
                    .flex()
                    .flex_col()
                    .child(new_voice)
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .children(voice)
                            .children(self.render_naming(Named::New(ChannelKind::Voice))),
                    )
                    .child(new_text.mt(px(12.)))
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .children(text)
                            .children(self.render_naming(Named::New(ChannelKind::Text))),
                    ),
            )
            .children(self.render_update(cx))
            .child(self.render_me(cx))
    }

    fn render_text_channel_row(&self, channel: &Channel, cx: &mut Context<Self>) -> AnyElement {
        let id = channel.id;
        if let Some(name) = self.render_naming(Named::Existing(id)) {
            return name.into_any_element();
        }
        let selected = self.current == Some(id);
        div()
            .id(("channel", id as u64))
            .debug_selector(|| format!("channel-{id}"))
            .h(px(40.))
            .px(px(14.))
            .rounded(px(13.))
            .flex()
            .items_center()
            .gap(px(11.))
            .map(|d| {
                if selected {
                    d.bg(palette::field())
                        .text_color(gpui::white())
                        .font_weight(FontWeight::EXTRA_BOLD)
                } else {
                    d.text_color(palette::soft())
                        .font_weight(FontWeight::SEMIBOLD)
                        .cursor_pointer()
                        .hover(|d| d.bg(palette::card()).text_color(gpui::white()))
                }
            })
            .on_mouse_down(MouseButton::Right, self.open_channel_menu(id, cx))
            .child(icon("hash", 17.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(channel.name.clone()),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.select(id, cx);
                this.composer
                    .update(cx, |input, cx| input.focus(window, cx));
            }))
            .into_any_element()
    }

    /// One voice channel: its name and who is in it. Click to join.
    fn render_voice_channel(&self, channel: &Channel, cx: &mut Context<Self>) -> AnyElement {
        let id = channel.id;
        if let Some(name) = self.render_naming(Named::Existing(id)) {
            return name.into_any_element();
        }
        let here = self.voice.channel() == Some(id);
        let people = self.chat.in_voice(id);
        let (shown, left_out) = shown_and_left_out(people.len());
        let overlapping = || {
            div()
                .flex_none()
                .rounded_full()
                .border_2()
                .border_color(palette::card())
        };
        let avatars = people.iter().take(shown).enumerate().map(|(n, person)| {
            let shares = person.state.stream.is_some();
            // Each one but the last lies partly below the next. (With negative
            // margins, the row would be too narrow for them.)
            let last = n + 1 == shown && left_out == 0;
            div()
                .debug_selector(|| format!("in-{id}-{n}"))
                .flex_none()
                .w(px(if last { 30. } else { 21. }))
                .child(
                    overlapping()
                        .size(px(30.))
                        .when(shares, |d| d.border_color(palette::live()))
                        .child(avatar(person.user.id, 26.)),
                )
        });
        let row: Stateful<_> = div()
            .id(("voice-channel", id as u64))
            .debug_selector(|| format!("voice-channel-{id}"))
            .h(px(54.))
            .pl(px(12.))
            .pr(px(9.))
            .rounded(px(16.))
            .bg(palette::card())
            .border_2()
            .border_color(if here {
                palette::accent()
            } else {
                palette::card()
            })
            .text_color(gpui::white())
            .font_weight(FontWeight::EXTRA_BOLD)
            .flex()
            .items_center()
            .gap(px(11.))
            .when(!here, |d| {
                d.cursor_pointer().hover(|d| d.bg(palette::field()))
            })
            .on_click(cx.listener(move |this, _, _, cx| this.join_voice(id, cx)))
            .on_mouse_down(MouseButton::Right, self.open_channel_menu(id, cx))
            .child(icon("voice", 18.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(channel.name.clone()),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .children(avatars)
                    .when(left_out > 0, |d| {
                        d.child(
                            overlapping()
                                .debug_selector(|| format!("more-in-{id}"))
                                .h(px(30.))
                                .px(px(7.))
                                .bg(palette::chosen())
                                .text_size(px(13.))
                                .flex()
                                .items_center()
                                .child(format!("+{left_out}")),
                        )
                    })
                    .when(people.is_empty(), |d| {
                        d.child(
                            div()
                                .text_size(px(14.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(palette::muted())
                                .child("Empty"),
                        )
                    }),
            );
        let row = if people.is_empty() {
            row
        } else {
            tip_on(row, names(&people))
        };
        row.into_any_element()
    }

    /// You, and the way out. That one is always there: a remembered server may
    /// never answer again.
    fn render_me(&self, cx: &mut Context<Self>) -> AnyElement {
        let row = div()
            .flex_none()
            .h(px(66.))
            .px(px(18.))
            .pr(px(12.))
            .flex()
            .items_center()
            .gap(px(11.));
        let me = self.chat.me.as_ref();
        let name = me.map_or(self.remembered.clone(), |me| me.display_name.clone().into());
        let trouble = match &self.connection {
            Connection::Online => None,
            Connection::Connecting { .. } => Some("connecting…"),
            Connection::Lost { .. } => Some("offline"),
        };
        let version = match nerve_update::RELEASE {
            Some(version) => format!("Nerve {version}"),
            None => "Nerve, not from a release".into(),
        };
        let tip = match me {
            Some(_) => format!("Change your picture ({version})"),
            None => version,
        };
        let me = tip_on(div().id("me"), tip)
            .debug_selector(|| "me".into())
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(11.))
            .when(me.is_some(), |d| {
                d.cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_panel(Panel::Profile, cx)))
            })
            .children(me.map(|me| avatar(me.id, 38.)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .line_height(px(19.))
                    .child(
                        div()
                            .truncate()
                            .font_weight(FontWeight::EXTRA_BOLD)
                            .text_color(gpui::white())
                            .child(name),
                    )
                    .children(trouble.map(|trouble| {
                        div()
                            .text_size(px(13.))
                            .text_color(palette::danger())
                            .child(trouble)
                    })),
            );
        row.child(me)
            .child(
                round_button("sign-out", "sign-out", "Sign out", Look::Plain, 42.)
                    .on_click(cx.listener(|this, _, _, cx| this.sign_out(cx))),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nerve_proto::{Role, StreamInfo, User, VoiceState};

    #[test]
    fn a_full_channel_shows_a_number() {
        assert_eq!(shown_and_left_out(0), (0, 0));
        assert_eq!(shown_and_left_out(4), (4, 0));
        assert_eq!(shown_and_left_out(5), (3, 2));
        assert_eq!(shown_and_left_out(30), (3, 27));
    }

    #[test]
    fn pointing_at_a_channel_names_everyone() {
        let user = |name: &str| User {
            id: 1,
            username: name.into(),
            display_name: name.into(),
            role: Role::Member,
            created_at: 0,
            avatar: None,
            avatar_given: false,
        };
        let state = |muted, deafened, stream: Option<&str>| VoiceState {
            user_id: 1,
            channel_id: 1,
            muted,
            deafened,
            stream: stream.map(|title| StreamInfo {
                title: title.into(),
                sound: true,
            }),
        };
        let (daniyar, lera, sonya) = (user("Daniyar"), user("Lera"), user("Sonya"));
        let person = |user, state| InVoice {
            user,
            state,
            speaking: false,
        };
        let people = [
            person(&daniyar, state(true, false, Some("Screen 1"))),
            person(&lera, state(true, true, None)),
            person(&sonya, state(false, false, None)),
        ];
        assert_eq!(
            names(&people),
            "Daniyar (shares Screen 1, muted), Lera (deafened), Sonya"
        );
    }
}
