//! Your own picture, and those of the others.

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    PathPromptOptions, StatefulInteractiveElement, Styled, div, px,
};
use nerve_app::avatar;
use nerve_app::client::ClientError;
use nerve_proto::{ServerEvent, User, UserId};
use std::collections::HashSet;
use std::path::PathBuf;

use super::super::art::{self, avatar as face};
use super::super::widgets::{accent, floating, remark, text_button};
use super::super::{Globals, on_tokio, palette};
use super::{ChatEvent, ChatView, Panel, sidebar};

/// The panel's distance from the window's edges; below it is your name.
const LEFT: f32 = 10.;
const BOTTOM: f32 = 74.;

#[derive(Default)]
pub struct ProfileUi {
    pub(super) open: bool,
    /// A new picture is on its way to the server.
    pub(super) busy: bool,
    /// Pictures being fetched, or that couldn't be: by person and name.
    asked: HashSet<(UserId, String)>,
}

impl ChatView {
    /// Fetch the pictures that people have and we don't, and forget those
    /// they don't have any more.
    pub(super) fn update_faces(&mut self, cx: &mut Context<Self>) {
        let mut missing = Vec::new();
        for user in self.chat.users() {
            match &user.avatar {
                None => art::forget_photo(user.id),
                Some(name) if art::photo_name(user.id).as_ref() != Some(name) => {
                    missing.push((user.id, name.clone()));
                }
                Some(_) => {}
            }
        }
        for wanted in missing {
            if !self.profile.asked.insert(wanted.clone()) {
                continue;
            }
            let api = self.api.clone();
            let (user, name) = wanted.clone();
            let fetched = on_tokio(cx, async move {
                let packed = api.avatar(user, &name).await?;
                let picture = tokio::task::spawn_blocking(move || avatar::unpack(&packed));
                picture.await?
            });
            cx.spawn(async move |this, cx| {
                let fetched = fetched.await;
                let _ = this.update(cx, |this, cx| {
                    let (user, name) = wanted;
                    match fetched {
                        Ok(picture) => {
                            this.profile.asked.remove(&(user, name.clone()));
                            // They may have chosen another one meanwhile.
                            let now = this.chat.user(user).and_then(|u| u.avatar.as_ref());
                            if now == Some(&name) {
                                art::set_photo(user, name, picture);
                                cx.notify();
                            }
                        }
                        // Again after the next reconnect or restart.
                        Err(err) => log::warn!("no picture of {user}: {err:#}"),
                    }
                });
            })
            .detach();
        }
    }

    /// After a reconnect, what failed before deserves another try.
    pub(super) fn retry_faces(&mut self) {
        self.profile.asked.clear();
    }

    fn choose_picture(&mut self, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Use as your picture".into()),
        });
        cx.spawn(async move |this, cx| {
            let path = match chosen.await {
                Ok(Ok(paths)) => paths.and_then(|p| p.into_iter().next()),
                Ok(Err(err)) => {
                    let text = format!("Can't show your files: {err:#}");
                    let _ = this.update(cx, |this, cx| this.notify_error(text, cx));
                    return;
                }
                Err(_) => return,
            };
            if let Some(path) = path {
                let _ = this.update(cx, |this, cx| this.use_picture(Some(path), cx));
            }
        })
        .detach();
    }

    /// Show the picture in this file to everyone, or your animal again.
    pub(super) fn use_picture(&mut self, file: Option<PathBuf>, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.profile.busy, true) {
            return;
        }
        cx.notify();
        let api = self.api.clone();
        let changed = on_tokio(cx, async move {
            let packed = match file {
                Some(file) => {
                    let packed = tokio::task::spawn_blocking(move || avatar::from_file(&file));
                    Some(packed.await??)
                }
                None => None,
            };
            anyhow::Ok(api.set_avatar(packed).await?)
        });
        cx.spawn(async move |this, cx| {
            let changed: anyhow::Result<User> = changed.await;
            let _ = this.update(cx, |this, cx| {
                this.profile.busy = false;
                match changed {
                    // The server tells everyone, but maybe later than this.
                    Ok(user) => {
                        this.apply_event(ServerEvent::UserUpdated { user }, cx);
                    }
                    Err(err) => {
                        let text = match err.downcast_ref::<ClientError>() {
                            Some(err) => format!("Couldn't change your picture: {err}"),
                            None => err.to_string(),
                        };
                        this.notify_error(text, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Over your name: your picture, and how to change it.
    pub(super) fn render_profile(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let me = self.chat.me.as_ref().filter(|_| self.profile.open)?;
        let busy = self.profile.busy;
        let choose = accent(text_button(
            "choose-picture",
            if busy {
                "One moment…"
            } else {
                "Choose a picture"
            },
        ))
        .w_full()
        .when(busy, |d| d.opacity(0.6))
        .when(!busy, |d| {
            d.on_click(cx.listener(|this, _, _, cx| this.choose_picture(cx)))
        });
        // Without an own picture, that's the server's for them, or the animal.
        let own = me.avatar.is_some() && !me.avatar_given;
        let animal = own.then(|| {
            text_button("remove-picture", "Remove my picture")
                .w_full()
                .bg(palette::chosen())
                .text_color(gpui::white())
                .hover(|d| d.bg(palette::border()))
                .when(!busy, |d| {
                    d.on_click(cx.listener(|this, _, _, cx| this.use_picture(None, cx)))
                })
        });
        let panel = floating()
            .debug_selector(|| "profile".into())
            .absolute()
            .left(px(LEFT))
            .bottom(px(BOTTOM))
            .w(px(sidebar::WIDTH - LEFT * 2.))
            .p(px(18.))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(8.))
            .on_mouse_down_out(self.click_outside(Panel::Profile, cx))
            .child(face(me.id, 112.))
            .child(
                div()
                    .max_w_full()
                    .truncate()
                    .text_size(px(18.))
                    .font_weight(FontWeight::EXTRA_BOLD)
                    .text_color(gpui::white())
                    .child(me.display_name.clone()),
            )
            .child(choose)
            .children(animal)
            .child(remark("Everyone sees the middle of it"))
            .when(cx.global::<Globals>().setup.is_some(), |d| {
                d.child(
                    text_button("install", "Install on this computer")
                        .w_full()
                        .bg(palette::chosen())
                        .text_color(gpui::white())
                        .hover(|d| d.bg(palette::border()))
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(ChatEvent::Install))),
                )
            })
            .child(remark(self.version_text(cx)).debug_selector(|| "version".into()));
        Some(panel.into_any_element())
    }
}
