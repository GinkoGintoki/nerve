//! "A new version is ready", above your name.

use std::time::{Duration, Instant};

use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};
use nerve_app::updater::Update;

use super::super::widgets::{accent, text_button, tip_on};
use super::super::{Globals, on_tokio, palette, this_version};
use super::ChatView;

/// The server tells when there's a new version. This is in case that was
/// missed, or the download failed.
const LOOK_AGAIN: Duration = Duration::from_secs(6 * 3600);
const TRY_AGAIN: Duration = Duration::from_secs(5 * 60);

#[derive(Default)]
pub struct UpdateUi {
    pub(super) found: Option<Update>,
    /// Now, if `None`.
    look_at: Option<Instant>,
    looking: bool,
    /// The last look found nothing newer.
    is_newest: bool,
}

impl ChatView {
    pub(super) fn look_for_update_soon(&mut self) {
        self.update.look_at = None;
    }

    /// Called every second.
    pub(super) fn look_for_update_if_due(&mut self, cx: &mut Context<Self>) {
        let due = self.update.look_at.is_none_or(|at| at <= Instant::now());
        if !due || self.update.looking {
            return;
        }
        self.update.look_at = Some(Instant::now() + LOOK_AGAIN);
        let Some(updater) = cx.global::<Globals>().updater.clone() else {
            return;
        };
        self.update.looking = true;
        let api = self.api.clone();
        let look = on_tokio(cx, async move { updater.check(&api).await });
        cx.spawn(async move |this, cx| {
            let found = look.await;
            let _ = this.update(cx, |this, cx| {
                this.update.looking = false;
                this.update.is_newest = matches!(found, Ok(None));
                match found {
                    Ok(found) => this.update.found = found,
                    Err(err) => {
                        log::info!("no new version for now: {err:#}");
                        this.update.look_at = Some(Instant::now() + TRY_AGAIN);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn restart(&mut self, cx: &mut Context<Self>) {
        let Some(updater) = &cx.global::<Globals>().updater else {
            return;
        };
        match nerve_update::start_again(updater.program()) {
            Ok(()) => cx.quit(),
            Err(err) => self.notify_error(format!("Couldn't start the new version: {err}"), cx),
        }
    }

    /// Which version this is, and whether there is a newer one.
    pub(super) fn version_text(&self, cx: &mut Context<Self>) -> String {
        let this = this_version();
        if cx.global::<Globals>().updater.is_none() {
            // It has no number, and stays as it is.
            return this.into();
        }
        match &self.update.found {
            Some(Update::Installed(version)) => format!("{this} · restart for {version}"),
            Some(Update::Refused { version, .. }) => format!("{this} · {version} is out"),
            None if self.update.is_newest => format!("{this} · up to date"),
            None => format!("{this} · looking for updates…"),
        }
    }

    pub(super) fn render_update(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (text, tip) = match self.update.found.as_ref()? {
            Update::Installed(version) => (format!("Nerve {version} is ready"), None),
            Update::Refused { version, why } => {
                let text = format!("Can't update to Nerve {version}");
                (text, Some(format!("Please install it by hand. {why}")))
            }
        };
        let ready = tip.is_none();
        let text = div().id("update-text").child(div().truncate().child(text));
        let text = match tip {
            Some(tip) => tip_on(text, tip),
            None => text,
        };
        let row = div()
            .debug_selector(|| "update".into())
            .flex_none()
            .h(px(52.))
            .mx(px(12.))
            .mt(px(8.))
            .pl(px(14.))
            .pr(px(7.))
            .rounded(px(16.))
            .bg(palette::card())
            .text_size(px(14.))
            .font_weight(FontWeight::BOLD)
            .text_color(if ready {
                gpui::white()
            } else {
                palette::danger()
            })
            .flex()
            .items_center()
            .gap(px(8.))
            .child(text.flex_1().min_w_0());
        if !ready {
            return Some(row.into_any_element());
        }
        let tip = if self.voice.channel().is_some() {
            "Start the new version. You'll leave the voice channel"
        } else {
            "Start the new version"
        };
        let button = accent(text_button("restart", "Restart"));
        let button = tip_on(button, tip).on_click(cx.listener(|this, _, _, cx| this.restart(cx)));
        Some(row.child(button).into_any_element())
    }
}
