//! Screen sharing on the main screen: the share panel, LIVE marks, and the
//! stream being watched.

use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, AppContext, Bounds, Context, Corners, Div, Entity, FontWeight, InteractiveElement,
    IntoElement, ParentElement, Pixels, Render, RenderImage, SharedString,
    StatefulInteractiveElement, Styled, Task, Window, canvas, div, px, size,
};
use gpui_component::slider::{Slider, SliderEvent, SliderState, SliderValue};
use nerve_app::state::InVoice;
use nerve_proto::{StreamInfo, UserId};
use nerve_voice::desktop::{self, Capturable, Kind};
use nerve_voice::stream::{Picture, Pictures, Quality, Sending, Share};

use super::super::art::{Landscape, icon, landscape};
use super::super::widgets::{
    Look, accent, floating, remark, round_button, shortened, small_heading, strip, switch_row,
    text_button, tip_on, white,
};
use super::super::{frame, palette};
use super::scene::{BUTTON, BUTTON_GAP, BUTTONS_WIDTH, STRIP_WIDTH, Seats};
use super::{ChatView, Panel, Place};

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
    /// Round corners and a dark edge, for a stream that lies on the page.
    framed: bool,
}

/// The dark edge around a stream.
const EDGE: f32 = 5.;
const ROUND: f32 = 18.;

/// Where a picture of this size goes: as big as fits, in the middle.
fn fit(picture: gpui::Size<f32>, space: Bounds<Pixels>) -> Bounds<Pixels> {
    let scale = (space.size.width / px(picture.width)).min(space.size.height / px(picture.height));
    let shown = size(px(picture.width * scale), px(picture.height * scale));
    Bounds::centered_at(space.center(), shown)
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
        let framed = self.framed;
        let Some(frame) = self.frame.clone() else {
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .when(framed, |d| d.rounded(px(ROUND)))
                .bg(palette::night())
                .text_color(palette::soft())
                .child("Waiting for the picture…");
        };
        let picture = canvas(
            |_, _, _| (),
            move |space, _, window, _| {
                let pixels = frame.size(0);
                let pixels = size(pixels.width.0 as f32, pixels.height.0 as f32);
                let mut round = Corners::default();
                let mut space = space;
                if framed {
                    space = space.inset(px(EDGE));
                    round = Corners::all(px(ROUND));
                }
                let place = fit(pixels, space);
                if framed {
                    let edge = gpui::fill(place.dilate(px(EDGE)), palette::night());
                    window.paint_quad(edge.corner_radii(px(ROUND + EDGE)));
                }
                let _ = window.paint_image(place, round, frame, 0, false);
            },
        );
        div()
            .size_full()
            .when(!framed, |d| d.bg(gpui::black()))
            .child(picture.size_full())
    }
}

fn live_badge() -> Div {
    div()
        .flex_none()
        .px(px(9.))
        .rounded_full()
        .text_size(px(12.))
        .line_height(px(20.))
        .font_weight(FontWeight::EXTRA_BOLD)
        .text_color(palette::live_text())
        .bg(palette::live())
        .child("Live")
}

/// The share choices, best first.
const QUALITIES: [(Quality, &str); 4] = [
    (Quality::QUAD_HD_60, "1440p 60 fps"),
    (Quality::QUAD_HD_30, "1440p 30 fps"),
    (Quality::FULL_HD_60, "1080p 60 fps"),
    (Quality::HD_30, "720p 30 fps"),
];

/// "1440p · 60 fps · graphics card": what your viewers get, and what makes it.
pub(super) fn describe(sending: &Sending) -> String {
    let by = if sending.on_graphics_card {
        "graphics card"
    } else {
        "processor"
    };
    format!("{}p · {} fps · {by}", sending.height, sending.fps)
}

/// What to say while you share `title`: how it goes out, once it does.
pub(super) fn describe_sharing(
    title: &str,
    sending: Option<&Sending>,
    viewers: Option<&[UserId]>,
) -> String {
    match (viewers, sending) {
        (Some([]), _) => "Nobody is watching".into(),
        (_, Some(sending)) => describe(sending),
        (_, None) => format!("Sharing {title}"),
    }
}

const SOUND_HINT: &str = if desktop::SYSTEM_PICKER {
    "Everything you hear, without the people in the call. With a window: only that program."
} else {
    "Everything you hear, without the people in the call."
};

impl ChatView {
    pub(super) fn sharing(&self) -> bool {
        self.voice
            .call
            .as_ref()
            .is_some_and(|c| c.sharing.is_some())
    }

    pub(super) fn open_share_panel(&mut self) {
        let sources = desktop::list();
        self.voice.share_panel = Some(SharePanel { sources });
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

    pub(super) fn stop_share(&mut self, cx: &mut Context<Self>) {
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
        if !self.can_watch() {
            return;
        }
        let pictures = match &mut self.voice.call {
            Some(call) => {
                call.watch(Some(user));
                call.pictures()
            }
            None => tokio::sync::watch::channel(None).1,
        };
        self.open_stream(user, pictures, cx);
    }

    /// Not while a broken connection comes back. Window tests have no call.
    fn can_watch(&self) -> bool {
        self.voice.call.is_some() || cfg!(test)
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
            framed: true,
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

    pub(super) fn toggle_theater(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.voice.theater = !self.voice.theater;
        self.show_theater_bar(cx);
        cx.notify();
        if window.is_fullscreen() != self.voice.theater {
            window.toggle_fullscreen();
        }
    }

    /// In full screen, the buttons come when the mouse moves and go again.
    fn show_theater_bar(&mut self, cx: &mut Context<Self>) {
        const STAY: Duration = Duration::from_millis(2500);
        let hidden = !self.theater_bar_shown();
        self.voice.theater_bar_until = Some(Instant::now() + STAY);
        if !hidden {
            return; // the task from last time is still waiting
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                let gone = this.update(cx, |this, cx| {
                    let gone = !this.theater_bar_shown();
                    if gone {
                        cx.notify();
                    }
                    gone
                });
                if gone.unwrap_or(true) {
                    break;
                }
            }
        })
        .detach();
    }

    fn theater_bar_shown(&self) -> bool {
        let until = self.voice.theater_bar_until;
        until.is_some_and(|until| Instant::now() < until)
    }

    /// Leave full screen when the stream is over, however it ended.
    pub(super) fn check_theater(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.voice.theater && !self.shows_stream() {
            self.voice.theater = false;
            if window.is_fullscreen() {
                cx.defer_in(window, |_, window, _| window.toggle_fullscreen());
            }
        }
    }

    /// Whether the stream fills the whole window.
    pub(super) fn theater(&self) -> bool {
        self.voice.theater && self.shows_stream()
    }

    /// Whether a stream is on screen.
    pub(super) fn shows_stream(&self) -> bool {
        self.voice.watching.as_ref().is_some_and(|w| !w.hidden)
    }

    /// Watching someone, but looking at the channels meanwhile.
    pub(super) fn watches_hidden(&self) -> bool {
        self.voice.watching.is_some() && !self.shows_stream()
    }

    /// Back to the channels, without leaving the stream.
    fn hide_stream(&mut self, cx: &mut Context<Self>) {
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

    /// Whether the text channel has a place next to a stream in a window of
    /// this width: there must be room, and you must want it.
    pub(super) fn chat_beside_stream(&self, width: f32) -> bool {
        width >= ROOM_FOR_CHAT && self.voice.settings.chat_beside_stream
    }

    /// Hides and shows the text channel next to the stream. While it's hidden,
    /// a dot says that someone wrote something.
    fn render_chat_button(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (look, tip) = if self.voice.settings.chat_beside_stream {
            (Look::Dark, "Hide chat")
        } else {
            (Look::Light, "Show chat")
        };
        let dot = div()
            .debug_selector(|| "unseen".into())
            .absolute()
            .top(px(1.))
            .right(px(1.))
            .size(px(13.))
            .rounded_full()
            .border_2()
            .border_color(palette::night())
            .bg(palette::accent());
        round_button("chat-beside-stream", "chat", tip, look, 44.)
            .relative()
            .when(self.voice.unseen, |d| d.child(dot))
            .on_click(cx.listener(|this, _, _, cx| this.toggle_chat(cx)))
    }

    /// Hides or shows the text channel next to a stream.
    pub(super) fn toggle_chat(&mut self, cx: &mut Context<Self>) {
        self.change_settings(|s| s.chat_beside_stream = !s.chat_beside_stream, cx);
    }

    /// Who shares a screen in your channel, as long as you watch nobody.
    pub(super) fn invited_by(&self) -> Vec<InVoice<'_>> {
        let Some(channel) = self.voice.channel() else {
            return Vec::new();
        };
        if self.voice.watching.is_some() || !self.can_watch() {
            return Vec::new();
        }
        let mut people = self.chat.in_voice(channel);
        people.retain(|p| p.state.stream.is_some() && self.chat.me_id() != Some(p.user.id));
        people
    }

    /// Over the call's buttons: everyone who shares, with a button to watch
    /// them. The "Live" mark alone doesn't look like something to click. If
    /// there's no room for `shown` of them, the rest can be scrolled to.
    pub(super) fn render_invitations(
        &self,
        shown: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let people = self.invited_by();
        if people.is_empty() {
            return None;
        }
        let invitations = people.iter().map(|person| {
            let id = person.user.id;
            let title = person.state.stream.as_ref().map(|s| s.title.clone());
            // " is sharing" and the button take the rest.
            let name = &person.user.display_name;
            let name = shortened(name, 74., 14., FontWeight::BOLD, window);
            let text = div()
                .id(("shares", id as u64))
                .whitespace_nowrap()
                .child(format!("{name} is sharing"));
            let watch = accent(text_button(format!("watch-{id}"), "Watch"))
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_watch(id, cx)));
            strip()
                .debug_selector(|| format!("invitation-{id}"))
                .flex_none()
                .w_full()
                .justify_between()
                .child(tip_on(text, title.unwrap_or_default()))
                .child(watch)
        });
        let height = shown as f32 * (BUTTON + BUTTON_GAP) - BUTTON_GAP;
        let list = div()
            .id("invitations")
            .debug_selector(|| "invitations".into())
            .w(px(BUTTONS_WIDTH))
            .max_h(px(height))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(BUTTON_GAP))
            .children(invitations.collect::<Vec<_>>());
        Some(list.into_any_element())
    }

    /// The name of whoever is being watched.
    fn watched_name(&self) -> Option<SharedString> {
        let watching = self.voice.watching.as_ref()?;
        let name = self.chat.user(watching.user)?.display_name.clone();
        Some(name.into())
    }

    /// Over the call's buttons: the way back to a stream behind the page.
    pub(super) fn render_hidden_stream(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.watches_hidden() {
            return None;
        }
        let text = format!("Watching {}", self.watched_name().unwrap_or_default());
        // The buttons take the rest.
        let text = shortened(&text, STRIP_WIDTH - 310., 14., FontWeight::BOLD, window);
        let back = text_button("back-to-stream", "Back to stream")
            .on_click(cx.listener(|this, _, _, cx| this.show_stream(cx)));
        Some(
            strip()
                .debug_selector(|| "hidden-stream".into())
                .max_w(px(STRIP_WIDTH))
                .child(div().mr(px(6.)).child(text))
                .child(accent(back))
                .child(self.render_stop_watching("stop-hidden-stream", cx))
                .into_any_element(),
        )
    }

    fn render_stop_watching(&self, name: &'static str, cx: &mut Context<Self>) -> impl IntoElement {
        white(text_button(name, "Stop watching"))
            .on_click(cx.listener(|this, _, _, cx| this.stop_watching(cx)))
    }

    /// Opens the share panel, or ends sharing.
    pub(super) fn render_share_button(&self, size: f32, cx: &mut Context<Self>) -> AnyElement {
        if self.sharing() {
            let look = Look::Accent;
            return round_button("share", "share-screen", "Stop sharing", look, size)
                .on_click(cx.listener(|this, _, _, cx| this.stop_share(cx)))
                .into_any_element();
        }
        let connected = self.voice.call.as_ref().is_some_and(|c| c.connected);
        let (look, tip) = if self.is_open(Panel::Share) {
            (Look::Light, "")
        } else {
            (Look::Dark, "Share screen")
        };
        let button = round_button("share", "share-screen", tip, look, size);
        if connected {
            button
                .on_click(cx.listener(|this, _, _, cx| this.toggle_panel(Panel::Share, cx)))
                .into_any_element()
        } else {
            button.opacity(0.5).cursor_default().into_any_element()
        }
    }

    /// What to share and how well, while choosing.
    pub(super) fn render_share_panel(
        &self,
        place: Place,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let panel = self.voice.share_panel.as_ref()?;
        let quality = self.voice.quality;
        let qualities = QUALITIES.map(|(q, label)| {
            let button = div()
                .id(label)
                .debug_selector(|| label.into())
                .flex_1()
                .h(px(40.))
                .rounded(px(13.))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(14.))
                .font_weight(FontWeight::BOLD)
                .whitespace_nowrap()
                .cursor_pointer();
            let button = if quality == q {
                button
                    .bg(palette::accent())
                    .text_color(palette::on_accent())
            } else {
                button
                    .bg(palette::field())
                    .hover(|d| d.bg(palette::chosen()))
            };
            button
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.voice.quality = q;
                    cx.notify();
                }))
        });

        let on = self.voice.share_sound;
        let hint = on.then(|| remark(SOUND_HINT).debug_selector(|| "sound-hint".into()));
        let sound = switch_row("share-sound", "Computer sound", hint, on).on_click(cx.listener(
            |this, _, _, cx| {
                this.voice.share_sound = !this.voice.share_sound;
                cx.notify();
            },
        ));

        let row = |n: usize, source: &Capturable, cx: &mut Context<Self>| {
            let source = source.clone();
            // Windows have longer names than screens: their column is wider.
            let (picture, room) = match source.kind {
                Kind::Screen => ("share-screen", 176.),
                Kind::Window => ("window", 236.),
            };
            let title = shortened(&source.title, room, 15., FontWeight::SEMIBOLD, window);
            div()
                .id(("share-source", n))
                .flex_none()
                .h(px(40.))
                .px(px(12.))
                .rounded(px(13.))
                .flex()
                .items_center()
                .gap(px(11.))
                .font_weight(FontWeight::SEMIBOLD)
                .cursor_pointer()
                .hover(|d| d.bg(palette::field()))
                .child(icon(picture, 17.))
                .child(div().whitespace_nowrap().child(title))
                .on_click(
                    cx.listener(move |this, _, _, cx| this.start_share(Some(source.clone()), cx)),
                )
        };
        let mut choices = div().flex_none().ml(px(-12.)).flex().gap(px(8.));
        if desktop::SYSTEM_PICKER {
            let pick = text_button("pick", "Choose screen or window…")
                .on_click(cx.listener(|this, _, _, cx| this.start_share(None, cx)));
            choices = choices.child(accent(pick).ml(px(12.)));
        } else {
            for kind in [Kind::Screen, Kind::Window] {
                let sources: Vec<_> = panel.sources.iter().filter(|s| s.kind == kind).collect();
                if sources.is_empty() {
                    continue;
                }
                let (title, first) = match kind {
                    Kind::Screen => ("Screens", 0),
                    Kind::Window => ("Windows", 1000),
                };
                let rows = sources.into_iter().enumerate();
                let column = div()
                    .flex_1()
                    .min_w_0()
                    .when(kind == Kind::Window, |d| d.flex_grow().flex_basis(px(60.)))
                    .flex()
                    .flex_col()
                    .child(small_heading(title).pl(px(12.)).pb(px(2.)))
                    .children(rows.map(|(n, source)| row(first + n, source, cx)));
                choices = choices.child(column);
            }
            if panel.sources.is_empty() {
                let nothing = "Nothing to share was found.";
                choices = choices.child(remark(nothing).pl(px(12.)));
            }
        }
        let content = div()
            .id("share-choices")
            .min_h_0()
            .overflow_y_scroll()
            .pr(px(20.))
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(div().flex_none().flex().gap(px(6.)).children(qualities))
            .child(sound.flex_none())
            .child(choices);
        let panel = place
            .put(floating())
            .debug_selector(|| "share-panel".into())
            .w(px(560.))
            .pt(px(12.))
            .pb(px(12.))
            .pl(px(20.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .on_mouse_down_out(self.click_outside(Panel::Share, cx))
            .child(self.panel_title("Share your screen".into(), Panel::Share, cx))
            .child(content);
        Some(panel.into_any_element())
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
            .when(watching, |d| {
                d.bg(palette::accent()).text_color(palette::on_accent())
            });
        let tip = match (is_me, watching) {
            (true, _) => format!("You share {}", stream.title),
            (false, true) if self.shows_stream() => "Stop watching".to_owned(),
            (false, true) => "Back to the stream".to_owned(),
            (false, false) => format!("Watch {}", stream.title),
        };
        let mark = tip_on(mark, tip);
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

    /// The stream's own controls: how loud it is, and the way out.
    fn render_stream_controls(&self, watching: &Watching, cx: &mut Context<Self>) -> Div {
        let sound = self.watched_stream().map(|s| s.sound);
        let percent = self.voice.settings.stream_volume * 100.0;
        let controls = strip().debug_selector(|| "stream-controls".into());
        let controls = match sound {
            Some(true) => controls.child(
                tip_on(div().id("stream-volume"), "How loud the stream is")
                    .debug_selector(|| "stream-volume".into())
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(icon("voice", 18.))
                    .child(div().w(px(84.)).child(Slider::new(&watching.volume)))
                    .child(
                        div()
                            .w(px(46.))
                            .whitespace_nowrap()
                            .child(format!("{percent:.0} %")),
                    ),
            ),
            _ => controls.child(
                div()
                    .debug_selector(|| "stream-silent".into())
                    .mr(px(6.))
                    .child("No sound"),
            ),
        };
        controls.child(self.render_stop_watching("stop-watching", cx))
    }

    fn watched_stream(&self) -> Option<StreamInfo> {
        let watching = self.voice.watching.as_ref()?;
        let people = self.chat.in_voice(self.voice.channel()?);
        let person = people.iter().find(|p| p.user.id == watching.user)?;
        person.state.stream.clone()
    }

    /// Whose stream it is, over the picture.
    fn render_stream_title(&self) -> Div {
        let name = self.watched_name().unwrap_or_default();
        div()
            .min_w_0()
            .flex()
            .items_baseline()
            .gap(px(12.))
            .child(
                div()
                    .flex_none()
                    .text_size(px(20.))
                    .font_weight(FontWeight::EXTRA_BOLD)
                    .child(format!("{name} is sharing")),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .children(self.watched_stream().map(|s| s.title)),
            )
    }

    /// The stream alone, on the whole screen.
    pub(super) fn render_theater(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let watching = self.voice.watching.as_ref()?;
        watching.view.update(cx, |view, _| view.framed = false);
        let bar = self.theater_bar_shown().then(|| {
            div()
                .absolute()
                .left(px(24.))
                .right(px(24.))
                .bottom(px(20.))
                .flex()
                .items_center()
                .gap(px(8.))
                .child(
                    strip()
                        .pr(px(18.))
                        .min_w_0()
                        .child(self.render_stream_title()),
                )
                .child(div().flex_1())
                .child(self.render_stream_controls(watching, cx))
                .child(self.render_call_buttons(cx))
                .child(
                    round_button(
                        "theater",
                        "full-screen",
                        "Exit full screen",
                        Look::Light,
                        46.,
                    )
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_theater(window, cx))),
                )
        });
        let whole = div()
            .id("theater")
            .debug_selector(|| "stream".into())
            .relative()
            .size_full()
            .bg(gpui::black())
            .text_color(gpui::white())
            .on_mouse_move(cx.listener(|this, _, _, cx| this.show_theater_bar(cx)))
            .child(watching.view.clone())
            .children(bar);
        Some(whole.into_any_element())
    }

    /// The stream over the landscape, with its people and buttons below and
    /// the text channel (`chat`) next to it if there's room.
    pub(super) fn render_stream(
        &self,
        chat: Option<AnyElement>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let watching = self.voice.watching.as_ref()?;
        watching.view.update(cx, |view, _| view.framed = true);
        let full = f32::from(window.viewport_size().width);
        let beside = if chat.is_some() { CHAT_WIDTH + GAP } else { 0. };
        let width = full - 2. * GAP - beside - 24.;

        // Both groups of buttons in one line if everyone still fits next to
        // them in full size; otherwise one over the other.
        let people = self
            .voice
            .channel()
            .map_or(0, |id| self.chat.in_voice(id).len());
        let one_line = width - (STREAM_CONTROLS + 8. + BUTTONS_WIDTH) - 14.;
        let two_lines = width - STREAM_CONTROLS.max(BUTTONS_WIDTH) - 14.;
        let biggest = Seats::for_people(1, two_lines, BELOW);
        let in_line = one_line > 0. && Seats::for_people(people, one_line, BELOW) == biggest;
        let space = if in_line {
            one_line
        } else {
            two_lines.max(80.)
        };
        let seats = Seats::for_people(people, space, BELOW);

        let header = div()
            .flex_none()
            .h(px(46.))
            .pl(px(frame::LEFT_OF_TOP_ROW))
            .flex()
            .items_center()
            .gap(px(12.))
            .child(
                round_button(
                    "show-channels",
                    "channels",
                    "Show channels",
                    Look::Dark,
                    44.,
                )
                .on_click(cx.listener(|this, _, _, cx| this.hide_stream(cx))),
            )
            .child(
                frame::moves_window("stream-title")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .child(self.render_stream_title()),
            )
            .when(full >= ROOM_FOR_CHAT, |d| {
                d.child(self.render_chat_button(cx))
            })
            .child(
                round_button("theater", "full-screen", "Full screen", Look::Dark, 44.)
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_theater(window, cx))),
            )
            .children(frame::buttons(window));
        let below = div()
            .flex_none()
            .pl(px(10.))
            .pr(px(6.))
            .pb(px(4.))
            .flex()
            .items_end()
            .justify_between()
            .gap(px(14.))
            .children(self.render_people_in_voice(seats, space, BELOW, window, cx))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .items_end()
                    .gap(px(8.))
                    .children(self.render_sharing(window, cx))
                    .child(
                        div()
                            .flex()
                            .gap(px(8.))
                            .when(!in_line, |d| d.flex_col().items_end())
                            .child(self.render_stream_controls(watching, cx))
                            .child(self.render_call_buttons(cx)),
                    ),
            );
        let stream = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .debug_selector(|| "stream".into())
                    .flex_1()
                    .min_h_0()
                    .child(watching.view.clone()),
            )
            .child(below);
        let whole = div()
            .relative()
            .size_full()
            .bg(palette::night())
            .text_color(gpui::white())
            .child(landscape(Landscape::Tall))
            .child(
                div()
                    .relative()
                    .size_full()
                    .p(px(GAP))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    // Over the chat, too: the window's buttons aren't its own.
                    .child(header)
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .gap(px(GAP))
                            .child(stream)
                            .children(chat.map(|chat| {
                                div()
                                    .debug_selector(|| "chat-beside".into())
                                    .flex_none()
                                    .w(px(CHAT_WIDTH))
                                    .rounded(px(22.))
                                    .overflow_hidden()
                                    .bg(palette::glass())
                                    .text_color(palette::text())
                                    .child(chat)
                            })),
                    ),
            );
        Some(whole.into_any_element())
    }

    /// Where a panel goes while a stream is on screen: over the buttons.
    pub(super) fn place_over_stream(&self, chat: bool, window_height: f32) -> Place {
        let beside = if chat { CHAT_WIDTH + GAP } else { 0. };
        let bottom = GAP + 4. + 46. + 12.;
        Place {
            right: GAP + 6. + beside,
            top: None,
            bottom: Some(bottom),
            most_height: window_height - bottom - GAP,
        }
    }
}

/// The text channel next to a stream.
const CHAT_WIDTH: f32 = 296.;
const GAP: f32 = 12.;
/// Volume and "Stop watching".
const STREAM_CONTROLS: f32 = 320.;
/// How much height the people under a stream may take.
const BELOW: f32 = 150.;
/// Narrower windows show a stream without the text channel.
const ROOM_FOR_CHAT: f32 = 1000.;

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

        // Nothing goes out while nobody watches, whatever it was before.
        let said = |sending, viewers| describe_sharing("Screen 1", sending, viewers);
        assert_eq!(said(Some(&sending), Some(&[])), "Nobody is watching");
        assert_eq!(said(None, Some(&[])), "Nobody is watching");
        assert_eq!(said(None, Some(&[2])), "Sharing Screen 1");
        assert_eq!(said(Some(&sending), Some(&[2])), describe(&sending));
        // A server too old to say who watches.
        assert_eq!(said(Some(&sending), None), describe(&sending));
        assert_eq!(said(None, None), "Sharing Screen 1");
    }

    #[test]
    fn a_stream_keeps_its_shape() {
        let space = Bounds::new(gpui::point(px(10.), px(20.)), size(px(800.), px(600.)));
        let wide = fit(size(1920., 1080.), space);
        assert_eq!(wide.size, size(px(800.), px(450.)));
        assert_eq!(wide.origin, gpui::point(px(10.), px(95.)));
        let high = fit(size(600., 1200.), space);
        assert_eq!(high.size, size(px(300.), px(600.)));
        assert_eq!(high.center(), space.center());
    }
}
