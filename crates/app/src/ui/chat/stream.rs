//! Screen sharing on the main screen: the share panel, LIVE marks, and the
//! stream being watched.

use std::sync::Arc;

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, AppContext, Context, Div, Entity, FontWeight, ImageSource, InteractiveElement,
    IntoElement, ObjectFit, ParentElement, Render, RenderImage, SharedString,
    StatefulInteractiveElement, Styled, StyledImage, Task, Window, div, img, px,
};
use gpui_component::Sizable;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::slider::{Slider, SliderEvent, SliderState, SliderValue};
use gpui_component::switch::Switch;
use gpui_component::tooltip::Tooltip;
use gpui_component::{Disableable, Selectable};
use nerve_app::state::InVoice;
use nerve_proto::{StreamInfo, UserId};
use nerve_voice::desktop::{self, Capturable, Kind};
use nerve_voice::stream::{Picture, Pictures, Quality, Sending, Share};

use super::super::palette;
use super::ChatView;

/// The share panel, while open.
pub struct SharePanel {
    /// Screens and windows, as they were when the panel opened.
    sources: Vec<Capturable>,
}

#[cfg(test)]
impl SharePanel {
    pub(super) fn with_nothing_to_share() -> Self {
        let sources = Vec::new();
        Self { sources }
    }
}

/// Watching someone's screen.
pub struct Watching {
    pub user: UserId,
    pub view: Entity<StreamView>,
    volume: Entity<SliderState>,
    /// Reading a text channel meanwhile; the stream goes on out of sight.
    hidden: bool,
    /// Hands each new picture to the view; stops when dropped.
    _feed: Task<()>,
}

/// The newest picture of the watched screen. A view of its own, so 60
/// pictures a second redraw only the picture.
pub struct StreamView {
    frame: Option<Arc<RenderImage>>,
    /// Drawn last time; removed from the graphics memory once replaced.
    last_painted: Option<Arc<RenderImage>>,
}

impl StreamView {
    fn show(&mut self, picture: &Picture) {
        let bgra = picture.take();
        // GPUI keeps B, G, R, A order, whatever the image type says.
        let image = image::RgbaImage::from_raw(picture.width, picture.height, bgra);
        if let Some(image) = image {
            self.frame = Some(Arc::new(RenderImage::new(vec![image::Frame::new(image)])));
        }
    }
}

impl Render for StreamView {
    fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(previous) = self.last_painted.take()
            && self
                .frame
                .as_ref()
                .is_none_or(|f| !Arc::ptr_eq(f, &previous))
        {
            let _ = window.drop_image(previous);
        }
        self.last_painted = self.frame.clone();
        let picture = match &self.frame {
            Some(frame) => img(ImageSource::Render(frame.clone()))
                .size_full()
                .object_fit(ObjectFit::Contain)
                .into_any_element(),
            None => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(palette::muted())
                .child("Waiting for the picture…")
                .into_any_element(),
        };
        div().size_full().bg(gpui::black()).child(picture)
    }
}

fn live_badge() -> Div {
    div()
        .flex_none()
        .px_1()
        .rounded_sm()
        .text_xs()
        .font_weight(FontWeight::BOLD)
        .text_color(gpui::white())
        .bg(palette::danger())
        .child("LIVE")
}

/// The share choices, best first.
const QUALITIES: [(Quality, &str); 4] = [
    (Quality::QUAD_HD_60, "1440p 60 fps"),
    (Quality::QUAD_HD_30, "1440p 30 fps"),
    (Quality::FULL_HD_60, "1080p 60 fps"),
    (Quality::HD_30, "720p 30 fps"),
];

/// "1440p · 60 fps · graphics card": what your viewers get, and what makes it.
fn describe(sending: &Sending) -> String {
    let by = if sending.on_graphics_card {
        "graphics card"
    } else {
        "processor"
    };
    format!("{}p · {} fps · {by}", sending.height, sending.fps)
}

const SOUND_HINT: &str = if desktop::SYSTEM_PICKER {
    "Everything you hear, without the people in the call. With a window: only that program."
} else {
    "Everything you hear, without the people in the call."
};

impl ChatView {
    fn sharing(&self) -> bool {
        self.voice
            .call
            .as_ref()
            .is_some_and(|c| c.sharing.is_some())
    }

    fn toggle_share_panel(&mut self, cx: &mut Context<Self>) {
        self.voice.share_panel = match self.voice.share_panel {
            Some(_) => None,
            None => Some(SharePanel {
                sources: desktop::list(),
            }),
        };
        cx.notify();
    }

    /// Share `what`, or what the system picker gives (`None`, on macOS).
    fn start_share(&mut self, what: Option<Capturable>, cx: &mut Context<Self>) {
        let (Some(call), Some(gateway)) = (&mut self.voice.call, &self.gateway) else {
            return;
        };
        let (quality, with_sound) = (self.voice.quality, self.voice.share_sound);
        let title = what.as_ref().map_or("Screen", |w| &w.title);
        let info = StreamInfo {
            title: title.chars().take(StreamInfo::MAX_TITLE).collect(),
            sound: with_sound,
        };
        let (screen, sound) = match what {
            Some(what) => desktop::capture(what, quality, with_sound),
            None => desktop::pick(quality, with_sound),
        };
        let share = Share {
            screen,
            sound,
            quality,
            encoders: None,
        };
        call.share(Some((share, info)), gateway);
        self.voice.share_panel = None;
        cx.notify();
    }

    fn stop_share(&mut self, cx: &mut Context<Self>) {
        if let (Some(call), Some(gateway)) = (&mut self.voice.call, &self.gateway) {
            call.share(None, gateway);
        }
        cx.notify();
    }

    /// Start watching `user`, or stop if already watching them. A stream
    /// hidden behind a text channel comes back instead.
    fn toggle_watch(&mut self, user: UserId, cx: &mut Context<Self>) {
        if self.voice.watching.as_ref().is_some_and(|w| w.user == user) {
            if self.shows_stream() {
                self.stop_watching(cx);
            } else {
                self.show_stream(cx);
            }
            return;
        }
        let Some(call) = &mut self.voice.call else {
            return;
        };
        call.watch(Some(user));
        let pictures = call.pictures();
        self.open_stream(user, pictures, cx);
    }

    /// Put the stream on screen.
    pub(super) fn open_stream(
        &mut self,
        user: UserId,
        mut pictures: Pictures,
        cx: &mut Context<Self>,
    ) {
        let view = cx.new(|_| StreamView {
            frame: None,
            last_painted: None,
        });
        let target = view.downgrade();
        let feed = cx.spawn(async move |_, cx| {
            while pictures.changed().await.is_ok() {
                let picture = pictures.borrow_and_update().clone();
                let shown = target.update(cx, |view, cx| {
                    match picture {
                        Some(picture) => view.show(&picture),
                        None => view.frame = None,
                    }
                    cx.notify();
                });
                if shown.is_err() {
                    break;
                }
            }
        });
        let now = self.voice.settings.stream_volume * 100.0;
        let volume = cx.new(|_| SliderState::new().max(200.).step(5.).default_value(now));
        cx.subscribe(&volume, |this, _, event, cx| {
            let SliderEvent::Change(SliderValue::Single(percent)) = *event else {
                return;
            };
            this.change_settings(|s| s.stream_volume = percent / 100.0, cx);
        })
        .detach();
        self.voice.watching = Some(Watching {
            user,
            view,
            volume,
            hidden: false,
            _feed: feed,
        });
        cx.notify();
    }

    pub(super) fn stop_watching(&mut self, cx: &mut Context<Self>) {
        if let Some(call) = &mut self.voice.call {
            call.watch(None);
        }
        self.voice.watching = None;
        self.voice.theater = false;
        cx.notify();
    }

    /// Stop watching someone who stopped sharing or left.
    pub(super) fn check_watching(&mut self, cx: &mut Context<Self>) {
        let Some(user) = self.voice.watching.as_ref().map(|w| w.user) else {
            return;
        };
        let still = self.voice.channel().is_some_and(|channel| {
            let people = self.chat.in_voice(channel);
            people
                .iter()
                .any(|p| p.user.id == user && p.state.stream.is_some())
        });
        if !still {
            self.stop_watching(cx);
        }
    }

    fn toggle_theater(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.voice.theater = !self.voice.theater;
        if window.is_fullscreen() != self.voice.theater {
            window.toggle_fullscreen();
        }
        cx.notify();
    }

    /// Whether the stream fills the whole window.
    pub(super) fn theater(&self) -> bool {
        self.voice.theater && self.shows_stream()
    }

    /// Whether a stream is on screen, in place of the text channel.
    pub(super) fn shows_stream(&self) -> bool {
        self.voice.watching.as_ref().is_some_and(|w| !w.hidden)
    }

    /// Make room for a text channel, without leaving the stream.
    pub(super) fn hide_stream(&mut self, cx: &mut Context<Self>) {
        if let Some(watching) = &mut self.voice.watching {
            watching.hidden = true;
            cx.notify();
        }
    }

    fn show_stream(&mut self, cx: &mut Context<Self>) {
        if let Some(watching) = &mut self.voice.watching {
            watching.hidden = false;
            cx.notify();
        }
    }

    /// The name of whoever is being watched.
    fn watched_name(&self) -> Option<SharedString> {
        let watching = self.voice.watching.as_ref()?;
        let name = self.chat.user(watching.user)?.display_name.clone();
        Some(name.into())
    }

    /// Above a text channel: the way back to the stream behind it.
    pub(super) fn render_hidden_stream(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let hidden = self.voice.watching.is_some() && !self.shows_stream();
        hidden.then(|| {
            div()
                .debug_selector(|| "hidden-stream".into())
                .flex_none()
                .px_4()
                .py_1()
                .flex()
                .items_center()
                .gap_2()
                .bg(palette::panel())
                .border_b_1()
                .border_color(palette::border())
                .text_sm()
                .text_color(palette::muted())
                .child(live_badge())
                .child(div().flex_1().min_w_0().truncate().child(format!(
                    "You're watching {}",
                    self.watched_name().unwrap_or_default()
                )))
                .child(
                    Button::new("back-to-stream")
                        .xsmall()
                        .primary()
                        .label("Back to stream")
                        .on_click(cx.listener(|this, _, _, cx| this.show_stream(cx))),
                )
                .child(
                    Button::new("stop-hidden-stream")
                        .ghost()
                        .xsmall()
                        .label("Stop watching")
                        .on_click(cx.listener(|this, _, _, cx| this.stop_watching(cx))),
                )
        })
    }

    /// "Share screen" / "Stop sharing", under the call buttons.
    pub(super) fn render_share_button(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.sharing() {
            let sending = self.voice.call.as_ref().and_then(|c| c.sending.as_ref());
            div()
                .flex()
                .flex_col()
                .gap_1()
                .children(sending.map(|sending| {
                    div()
                        .debug_selector(|| "sending".into())
                        .text_xs()
                        .text_color(palette::muted())
                        .truncate()
                        .child(describe(sending))
                }))
                .child(
                    Button::new("stop-share")
                        .xsmall()
                        .danger()
                        .w_full()
                        .label("Stop sharing")
                        .on_click(cx.listener(|this, _, _, cx| this.stop_share(cx))),
                )
                .into_any_element()
        } else {
            let connected = self.voice.call.as_ref().is_some_and(|c| c.connected);
            Button::new("share")
                .xsmall()
                .w_full()
                .label("Share screen")
                .selected(self.voice.share_panel.is_some())
                .disabled(!connected)
                .on_click(cx.listener(|this, _, _, cx| this.toggle_share_panel(cx)))
                .into_any_element()
        }
    }

    /// What to share and how well, while choosing.
    pub(super) fn render_share_panel(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let panel = self.voice.share_panel.as_ref()?;
        let quality = self.voice.quality;
        let button = |n: usize, cx: &mut Context<Self>| {
            let (q, label) = QUALITIES[n];
            div().flex_1().debug_selector(|| label.into()).child(
                Button::new(("quality", n))
                    .xsmall()
                    .w_full()
                    .label(label)
                    .when(quality == q, |b| b.primary())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.voice.quality = q;
                        cx.notify();
                    })),
            )
        };
        // Four in one row are too wide for the channel list.
        let qualities = [[0, 1], [2, 3]].map(|row| {
            let buttons = row.map(|n| button(n, cx));
            div().flex().gap_1().children(buttons)
        });
        let heading = |text: &'static str| {
            div()
                .mt_1()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette::faint())
                .child(text)
        };
        let row = |n: usize, source: &Capturable, cx: &mut Context<Self>| {
            let source = source.clone();
            div()
                .id(("share-source", n))
                .px_2()
                .py_1()
                .rounded_md()
                .text_sm()
                .truncate()
                .cursor_pointer()
                .hover(|d| d.bg(palette::hover()))
                .child(source.title.clone())
                .on_click(
                    cx.listener(move |this, _, _, cx| this.start_share(Some(source.clone()), cx)),
                )
        };
        let mut choices = div().flex().flex_col();
        if desktop::SYSTEM_PICKER {
            choices = choices.child(
                Button::new("pick")
                    .xsmall()
                    .primary()
                    .label("Choose screen or window…")
                    .on_click(cx.listener(|this, _, _, cx| this.start_share(None, cx))),
            );
        } else {
            for kind in [Kind::Screen, Kind::Window] {
                let sources: Vec<_> = panel.sources.iter().filter(|s| s.kind == kind).collect();
                if sources.is_empty() {
                    continue;
                }
                choices = choices.child(heading(match kind {
                    Kind::Screen => "SCREENS",
                    Kind::Window => "WINDOWS",
                }));
                for (n, source) in sources.into_iter().enumerate() {
                    let n = n + if kind == Kind::Window { 1000 } else { 0 };
                    choices = choices.child(row(n, source, cx));
                }
            }
            if panel.sources.is_empty() {
                choices = choices.child(
                    div()
                        .text_sm()
                        .text_color(palette::muted())
                        .child("Nothing to share was found."),
                );
            }
        }
        Some(
            div()
                .id("share-panel")
                .max_h(px(320.))
                .overflow_y_scroll()
                .px_3()
                .py_2()
                .flex()
                .flex_col()
                .gap_1()
                .bg(palette::panel())
                .border_b_1()
                .border_color(palette::border())
                .child(heading("QUALITY"))
                .children(qualities)
                .child(heading("SOUND"))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_sm()
                        .child("Computer sound")
                        .child(
                            div().debug_selector(|| "share-sound".into()).child(
                                Switch::new("share-sound")
                                    .small()
                                    .checked(self.voice.share_sound)
                                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                                        this.voice.share_sound = *on;
                                        cx.notify();
                                    })),
                            ),
                        ),
                )
                .when(self.voice.share_sound, |d| {
                    d.child(
                        div()
                            .debug_selector(|| "sound-hint".into())
                            .text_xs()
                            .text_color(palette::faint())
                            .whitespace_normal()
                            .child(SOUND_HINT),
                    )
                })
                .child(choices),
        )
    }

    /// The LIVE mark next to someone who shares; click it to watch.
    pub(super) fn render_live_mark(
        &self,
        person: &InVoice,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let stream = person.state.stream.as_ref()?;
        let id = person.user.id;
        let watching = self.voice.watching.as_ref().is_some_and(|w| w.user == id);
        let is_me = self.chat.me_id() == Some(id);
        let mark = live_badge()
            .id(("live", id as u64))
            .debug_selector(|| format!("live-{id}"))
            .when(watching, |d| d.bg(palette::accent()));
        let tip = match (is_me, watching) {
            (true, _) => format!("You share {}", stream.title),
            (false, true) if self.shows_stream() => "Stop watching".to_owned(),
            (false, true) => "Back to the stream".to_owned(),
            (false, false) => format!("Watch {}", stream.title),
        };
        let mark = mark.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx));
        let mark = if is_me {
            mark
        } else {
            mark.cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.toggle_watch(id, cx);
                }))
        };
        Some(mark.into_any_element())
    }

    /// The stream being watched, with its title bar; `None` when not watching.
    pub(super) fn render_stream(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let watching = self.voice.watching.as_ref()?;
        let name = self.watched_name().unwrap_or_default();
        let stream = self.voice.channel().and_then(|channel| {
            let people = self.chat.in_voice(channel);
            let person = people.iter().find(|p| p.user.id == watching.user)?;
            person.state.stream.clone()
        });
        let (title, sound) = stream.map(|s| (s.title, s.sound)).unzip();
        let percent = self.voice.settings.stream_volume * 100.0;
        let sound = div()
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .text_xs()
            .text_color(palette::muted())
            .map(|d| match sound {
                Some(true) => d
                    .debug_selector(|| "stream-volume".into())
                    .child("Volume")
                    .child(div().w(px(100.)).child(Slider::new(&watching.volume)))
                    .child(div().w(px(36.)).child(format!("{percent:.0} %"))),
                _ => d
                    .debug_selector(|| "stream-silent".into())
                    .child("No sound"),
            });
        let theater = self.theater();
        Some(
            div()
                .size_full()
                .flex()
                .flex_col()
                .bg(gpui::black())
                .child(
                    div()
                        .h(px(36.))
                        .flex_none()
                        .px_3()
                        .flex()
                        .items_center()
                        .gap_2()
                        .bg(palette::sidebar())
                        .child(live_badge())
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(name))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_sm()
                                .text_color(palette::muted())
                                .children(title),
                        )
                        .child(sound)
                        .child(
                            Button::new("theater")
                                .ghost()
                                .xsmall()
                                .label(if theater {
                                    "Exit full screen"
                                } else {
                                    "Full screen"
                                })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.toggle_theater(window, cx)
                                })),
                        )
                        .child(
                            Button::new("stop-watching")
                                .ghost()
                                .xsmall()
                                .label("Stop watching")
                                .on_click(cx.listener(|this, _, _, cx| this.stop_watching(cx))),
                        ),
                )
                .child(div().flex_1().min_h_0().child(watching.view.clone())),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sharers_see_what_their_viewers_get() {
        let mut sending = Sending {
            width: 2560,
            height: 1440,
            fps: 59,
            on_graphics_card: true,
        };
        assert_eq!(describe(&sending), "1440p · 59 fps · graphics card");
        sending.on_graphics_card = false;
        assert_eq!(describe(&sending), "1440p · 59 fps · processor");
    }
}
