//! Everyone on the server, in a small panel over the messages.

use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};
use nerve_proto::{Role, User};

use super::super::art::{avatar, fade, icon};
use super::super::palette;
use super::super::widgets::{floating, small_heading};
use super::{ChatView, Panel, Place};

/// The color of someone's name.
pub fn name_color(role: Option<Role>) -> gpui::Hsla {
    match role {
        Some(Role::Owner) => palette::owner(),
        Some(Role::Admin) => palette::accent(),
        _ => gpui::white(),
    }
}

impl ChatView {
    /// "6 online": opens the list.
    pub(super) fn render_people_button(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let online = self.chat.members().0.len();
        div()
            .id("people")
            .debug_selector(|| "people".into())
            .flex_none()
            .h(px(40.))
            .px(px(12.))
            .rounded(px(13.))
            .flex()
            .items_center()
            .gap(px(9.))
            .text_size(px(14.))
            .font_weight(FontWeight::BOLD)
            .text_color(palette::soft())
            .cursor_pointer()
            .hover(|d| d.bg(palette::field()).text_color(gpui::white()))
            .child(icon("people", 17.))
            .child(format!("{online} online"))
            .on_click(cx.listener(|this, _, _, cx| this.toggle_panel(Panel::People, cx)))
    }

    pub(super) fn render_people(&self, place: Place, cx: &mut Context<Self>) -> AnyElement {
        let (online, offline) = self.chat.members();
        let entry = |user: &User, online: bool| {
            // Whoever is in a voice channel can be joined there.
            let voice = self.chat.channels().iter().find(|c| {
                let people = self.chat.in_voice(c.id);
                people.iter().any(|p| p.user.id == user.id)
            });
            div()
                .flex_none()
                .min_h(px(46.))
                .flex()
                .items_center()
                .gap(px(12.))
                .opacity(if online { 1. } else { 0.55 })
                .child(avatar(user.id, 34.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .line_height(px(19.))
                        .child(
                            div()
                                .truncate()
                                .font_weight(FontWeight::BOLD)
                                .text_color(name_color(Some(user.role)))
                                .child(user.display_name.clone()),
                        )
                        .children(voice.map(|channel| {
                            div()
                                .truncate()
                                .text_size(px(13.))
                                .text_color(palette::muted())
                                .child(channel.name.clone())
                        })),
                )
        };
        let online_rows: Vec<_> = online.iter().map(|u| entry(u, true)).collect();
        let offline_rows: Vec<_> = offline.iter().map(|u| entry(u, false)).collect();
        let title = format!("Online, {}", online.len());
        let list = div()
            .id("people-list")
            .max_h_full()
            .pr(px(6.))
            .pb(px(16.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .children(online_rows)
            .children((!offline.is_empty()).then(|| {
                let text = format!("Offline, {}", offline.len());
                small_heading(text).flex_none().mt(px(12.)).mb(px(2.))
            }))
            .children(offline_rows);
        place
            .put(floating())
            .debug_selector(|| "members".into())
            .w(px(300.))
            .pt(px(12.))
            .pb(px(4.))
            .pl(px(20.))
            .pr(px(8.))
            .flex()
            .flex_col()
            .gap(px(4.))
            .on_mouse_down_out(self.click_outside(Panel::People, cx))
            .child(self.panel_title(title.into(), Panel::People, cx))
            .child(
                div()
                    .relative()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(list)
                    // There may be more below.
                    .child(fade(palette::card(), 26., false)),
            )
            .into_any_element()
    }
}
