//! What admins do with channels: create, rename and delete them.

use gpui::{
    AnyElement, App, AppContext, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    MouseButton, MouseDownEvent, ParentElement, Pixels, Point, StatefulInteractiveElement, Styled,
    Window, anchored, deferred, div, px,
};
use gpui_component::input::{Input, InputEvent, InputState};
use nerve_proto::{ChannelId, ChannelKind};

use super::super::palette;
use super::super::widgets::{floating, remark, text_button};
use super::super::{on_tokio, widgets};
use super::{ChatView, Panel};

/// What a name is being typed for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Named {
    New(ChannelKind),
    Existing(ChannelId),
}

/// The field for a channel's name in the list of channels, while open.
pub struct Naming {
    pub what: Named,
    pub input: Entity<InputState>,
}

/// What a right click on a channel opens.
pub struct ChannelMenu {
    pub channel: ChannelId,
    at: Point<Pixels>,
    /// "Delete" was clicked: ask whether that's meant.
    deleting: bool,
}

impl ChatView {
    pub(super) fn is_admin(&self) -> bool {
        self.chat.me.as_ref().is_some_and(|me| me.role.is_admin())
    }

    /// The field where `what` gets its name, if that's what is being typed.
    pub(super) fn render_naming(&self, what: Named) -> Option<impl IntoElement + use<>> {
        let naming = self.naming.as_ref().filter(|n| n.what == what)?;
        let input = Input::new(&naming.input).bg(palette::card());
        Some(
            div()
                .debug_selector(|| "channel-name".into())
                .flex_none()
                .child(input),
        )
    }

    pub(super) fn start_naming(
        &mut self,
        what: Named,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_panels();
        let (hint, now) = match what {
            Named::New(ChannelKind::Text) => ("new-channel", String::new()),
            Named::New(ChannelKind::Voice) => ("New channel", String::new()),
            Named::Existing(id) => {
                let channel = self.chat.channel(id);
                ("Name", channel.map_or(String::new(), |c| c.name.clone()))
            }
        };
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(hint)
                .default_value(now)
        });
        cx.subscribe_in(
            &input,
            window,
            move |this, input, event: &InputEvent, window, cx| {
                // Of an earlier field, which is gone.
                if this.naming.as_ref().is_none_or(|n| n.input != *input) {
                    return;
                }
                match event {
                    InputEvent::PressEnter { .. } => {
                        let name = input.read(cx).value().trim().to_string();
                        this.stop_naming(window, cx);
                        if !name.is_empty() {
                            this.name_channel(what, name, cx);
                        }
                    }
                    InputEvent::Blur => {
                        this.naming = None;
                        cx.notify();
                    }
                    _ => {}
                }
            },
        )
        .detach();
        input.update(cx, |input, cx| input.focus(window, cx));
        self.naming = Some(Naming { what, input });
        cx.notify();
    }

    /// Closes the field and gives the keyboard back. Returns whether there
    /// was one.
    pub(super) fn stop_naming(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.naming.take().is_none() {
            return false;
        }
        self.composer
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
        true
    }

    fn name_channel(&mut self, what: Named, name: String, cx: &mut Context<Self>) {
        let api = self.api.clone();
        let request = on_tokio(cx, async move {
            match what {
                Named::New(kind) => api.create_channel(&name, kind).await,
                Named::Existing(id) => api.rename_channel(id, &name).await,
            }
        });
        cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| match (result, what) {
                (Ok(channel), Named::New(ChannelKind::Text)) => this.select(channel.id, cx),
                // Joining is up to them.
                (Ok(_), _) => {}
                (Err(err), Named::New(_)) => {
                    this.notify_error(format!("Couldn't create the channel: {err}"), cx)
                }
                (Err(err), Named::Existing(_)) => {
                    this.notify_error(format!("Couldn't rename the channel: {err}"), cx)
                }
            });
        })
        .detach();
    }

    fn delete_channel(&mut self, channel: ChannelId, cx: &mut Context<Self>) {
        self.close_panels();
        cx.notify();
        let api = self.api.clone();
        let request = on_tokio(cx, async move { api.delete_channel(channel).await });
        cx.spawn(async move |this, cx| {
            if let Err(err) = request.await {
                let _ = this.update(cx, |this, cx| {
                    this.notify_error(format!("Couldn't delete the channel: {err}"), cx)
                });
            }
        })
        .detach();
    }

    /// For a channel's row: opens its menu, if it's of any use to this person.
    pub(super) fn open_channel_menu(
        &self,
        channel: ChannelId,
        cx: &mut Context<Self>,
    ) -> impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static {
        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
            if event.button == MouseButton::Right && this.is_admin() {
                this.close_panels();
                this.channel_menu = Some(ChannelMenu {
                    channel,
                    at: event.position,
                    deleting: false,
                });
                cx.notify();
            }
        })
    }

    pub(super) fn render_channel_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.channel_menu.as_ref()?;
        let channel = self.chat.channel(menu.channel)?;
        let (id, text) = (channel.id, channel.kind == ChannelKind::Text);
        let name = match text {
            true => format!("#{}", channel.name),
            false => channel.name.clone(),
        };
        let entry = |name: &'static str, label: &'static str| {
            div()
                .id(name)
                .debug_selector(|| name.into())
                .h(px(38.))
                .px(px(12.))
                .rounded(px(11.))
                .flex()
                .items_center()
                .font_weight(FontWeight::SEMIBOLD)
                .cursor_pointer()
                .child(label)
        };
        let panel = floating()
            .debug_selector(|| "channel-menu".into())
            .rounded(px(16.))
            .p(px(6.))
            .flex()
            .flex_col()
            .on_mouse_down_out(self.click_outside(Panel::Channel(id), cx));
        let panel = if menu.deleting {
            let text = match text {
                true => "Its messages are lost for good.",
                false => "Whoever is in there leaves the call.",
            };
            panel
                .w(px(290.))
                .p(px(16.))
                .gap(px(10.))
                .child(
                    div()
                        .truncate()
                        .font_weight(FontWeight::EXTRA_BOLD)
                        .text_color(gpui::white())
                        .child(format!("Delete {name}?")),
                )
                .child(remark(text))
                .child(
                    div()
                        .flex()
                        .gap(px(8.))
                        .child(
                            text_button("really-delete", "Delete")
                                .flex_1()
                                .bg(palette::leave())
                                .text_color(gpui::white())
                                .hover(|d| d.bg(palette::leave_over()))
                                .on_click(
                                    cx.listener(move |this, _, _, cx| this.delete_channel(id, cx)),
                                ),
                        )
                        .child(
                            widgets::white(text_button("keep-channel", "Keep it"))
                                .flex_1()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.close_panels();
                                    cx.notify();
                                })),
                        ),
                )
        } else {
            panel
                .w(px(180.))
                .child(
                    entry("rename-channel", "Rename")
                        .hover(|d| d.bg(palette::field()).text_color(gpui::white()))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.start_naming(Named::Existing(id), window, cx)
                        })),
                )
                .child(
                    entry("delete-channel", "Delete…")
                        .text_color(palette::danger())
                        .hover(|d| d.bg(palette::leave()).text_color(gpui::white()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(menu) = &mut this.channel_menu {
                                menu.deleting = true;
                            }
                            cx.notify();
                        })),
                )
        };
        let panel = anchored()
            .position(menu.at)
            .snap_to_window_with_margin(px(8.))
            .child(panel);
        Some(deferred(panel).with_priority(1).into_any_element())
    }
}
