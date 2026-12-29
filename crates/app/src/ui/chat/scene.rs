//! The voice channel you're in: the landscape over the messages, the people
//! in the channel, and the call's buttons.

use std::time::Duration;

use gpui::prelude::FluentBuilder;
use gpui::{
    Animation, AnimationExt, AnyElement, Context, Corner, Div, FontWeight, InteractiveElement,
    IntoElement, ParentElement, StatefulInteractiveElement, Styled, Window, anchored, deferred,
    div, ease_out_quint, point, px,
};
use gpui_component::slider::Slider;
use nerve_app::state::InVoice;
use nerve_app::voice::Switches;

use super::super::art::{Landscape, avatar_in_motion, fade, icon, landscape};
use super::super::widgets::{
    Look, floating, round_button, shortened, strip, text_button, tip_on, white,
};
use super::super::{frame, palette};
use super::{ChatView, Panel, sidebar};

/// How the people in a voice channel are drawn. Everyone gets a cell of the
/// same size, with room to grow, so nobody moves when someone speaks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Seats {
    pub avatar: f32,
    /// The avatar of someone who speaks.
    speaking: f32,
    cell: f32,
    pub row: f32,
    name: f32,
    /// Use this size only up to so many rows.
    most_rows: usize,
}

/// The line around an avatar and the gap to it, on each side.
const RING: f32 = 6.;

/// From a few friends to the whole server in one channel.
const SEATS: [Seats; 3] = [
    Seats {
        avatar: 76.,
        speaking: 88.,
        cell: 104.,
        row: 126.,
        name: 14.,
        most_rows: 1,
    },
    Seats {
        avatar: 54.,
        speaking: 54.,
        cell: 78.,
        row: 88.,
        name: 13.,
        most_rows: 2,
    },
    Seats {
        avatar: 42.,
        speaking: 42.,
        cell: 57.,
        row: 74.,
        name: 12.,
        most_rows: usize::MAX,
    },
];

impl Seats {
    /// The biggest seats with which `people` fit into this space. When even
    /// the smallest don't fit, there's a scroll bar.
    pub fn for_people(people: usize, width: f32, height: f32) -> Self {
        let fitting = SEATS.iter().find(|seats| {
            let rows = people.div_ceil(seats.columns(width));
            rows <= seats.most_rows && rows as f32 * seats.row <= height
        });
        *fitting.unwrap_or(&SEATS[2])
    }

    fn columns(&self, width: f32) -> usize {
        ((width / self.cell) as usize).max(1)
    }
}

/// The call's round buttons.
pub const BUTTON: f32 = 46.;
pub const BUTTON_GAP: f32 = 8.;
/// All five of them in a row.
pub const BUTTONS_WIDTH: f32 = 5. * BUTTON + 4. * BUTTON_GAP;
/// The widest strip over them ("Watching …", "You share …").
pub const STRIP_WIDTH: f32 = 430.;

const LEFT: f32 = 26.;
const RIGHT: f32 = 24.;
/// From the top to below the channel's name and "4 in voice".
const TITLE: f32 = 84.;
const BOTTOM: f32 = 24.;

/// The least and the most height for your own stream.
const LEAST_OWN: f32 = 60.;
const MOST_OWN: f32 = 118.;

/// How the space over the messages is divided.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Scene {
    pub height: f32,
    pub seats: Seats,
    people_width: f32,
    people_height: f32,
    /// So many offers to watch someone's stream are in sight.
    invitations: usize,
    /// How high your own stream is shown; 0 without one, or without room.
    own_stream: f32,
    /// The window is so narrow that the buttons go under the people.
    stacked: bool,
}

impl Scene {
    /// For a column of this `width` in a window of this height; `strips` is
    /// how many strips there are over the buttons, and `streams` how many can
    /// be watched. Those are only as wide as the buttons: nobody's face moves
    /// when a stream starts. If you share something yourself (`shares`), you
    /// see it in what room is left over that.
    pub fn new(
        people: usize,
        width: f32,
        window_height: f32,
        strips: usize,
        streams: usize,
        shares: bool,
    ) -> Self {
        let inside = width - LEFT - RIGHT;
        let right = if strips > 0 {
            STRIP_WIDTH.max(BUTTONS_WIDTH)
        } else {
            BUTTONS_WIDTH
        };
        let beside = inside - right - 14.;
        let stacked = beside < 2. * SEATS[0].cell;
        let usual = (window_height * 0.46).min(358.);
        let buttons = |strips: usize| BUTTON + strips as f32 * (BUTTON + BUTTON_GAP);
        let left = usual - TITLE - BOTTOM - buttons(strips);
        let room = if stacked {
            1
        } else {
            ((left / (BUTTON + BUTTON_GAP)) as usize).max(1)
        };
        let invitations = streams.min(room);
        let left = left - invitations as f32 * (BUTTON + BUTTON_GAP) - BUTTON_GAP;
        let own_stream = if shares && !stacked && left >= LEAST_OWN {
            left.min(MOST_OWN).floor()
        } else {
            0.
        };
        let buttons = buttons(strips + invitations);
        let below = if stacked { buttons + BUTTON_GAP } else { 0. };
        let content = if stacked {
            below + SEATS[2].row
        } else {
            SEATS[2].row.max(buttons)
        };
        let height = usual.max(TITLE + BOTTOM + content);
        let people_width = if stacked { inside } else { beside };
        let people_height = height - TITLE - BOTTOM - below;
        Self {
            height,
            seats: Seats::for_people(people, people_width, people_height),
            people_width,
            people_height,
            invitations,
            own_stream,
            stacked,
        }
    }
}

impl ChatView {
    pub(super) fn scene(&self, window: &Window) -> Option<Scene> {
        let channel = self.voice.channel()?;
        let size = window.viewport_size();
        let width = f32::from(size.width) - sidebar::WIDTH;
        let strips = usize::from(self.watches_hidden()) + usize::from(self.sharing());
        let streams = self.invited_by().len();
        let people = self.chat.in_voice(channel).len();
        let height = f32::from(size.height);
        let shares = self.sharing();
        Some(Scene::new(people, width, height, strips, streams, shares))
    }

    /// The voice channel, over the text channel.
    pub(super) fn render_scene(
        &self,
        scene: Scene,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let channel = self.voice.channel()?;
        let name = self.chat.channel(channel).map(|c| c.name.clone());
        let people = self.render_people_in_voice(
            scene.seats,
            scene.people_width,
            scene.people_height,
            window,
            cx,
        )?;
        let title = frame::moves_window("voice-title")
            .flex_1()
            .min_w_0()
            .pt(px(6.))
            .child(
                div()
                    .truncate()
                    .text_size(px(30.))
                    .line_height(px(35.))
                    .font_weight(FontWeight::EXTRA_BOLD)
                    .children(name),
            )
            .child(
                div()
                    .debug_selector(|| "voice-status".into())
                    .font_weight(FontWeight::BOLD)
                    .child(self.voice_status()),
            );
        let whole = div()
            .debug_selector(|| "scene".into())
            .flex_none()
            .relative()
            .h(px(scene.height))
            .overflow_hidden()
            .bg(palette::night())
            .text_color(gpui::white())
            .child(landscape(Landscape::Wide))
            .child(fade(palette::bg(), 34., false))
            .child(
                div()
                    .absolute()
                    .top(px(8.))
                    .left(px(LEFT))
                    .right(px(10.))
                    .flex()
                    .items_start()
                    .child(title)
                    .children(frame::buttons(window)),
            )
            .child(
                div()
                    .absolute()
                    .left(px(LEFT))
                    .right(px(RIGHT))
                    .bottom(px(BOTTOM))
                    .flex()
                    .items_end()
                    .justify_between()
                    .gap(px(BUTTON_GAP))
                    .when(scene.stacked, |d| d.flex_col().items_start())
                    .child(people)
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .flex_col()
                            .items_end()
                            .gap(px(BUTTON_GAP))
                            .children(self.render_hidden_stream(window, cx))
                            .children(self.render_invitations(scene.invitations, window, cx))
                            .children(self.render_own(scene.own_stream, cx))
                            .children(self.render_sharing(window, cx))
                            .child(self.render_call_buttons(cx)),
                    ),
            );
        Some(whole.into_any_element())
    }

    /// "4 in voice, 42 ms".
    pub(super) fn voice_status(&self) -> String {
        let call = self.voice.call.as_ref();
        if !call.is_some_and(|c| c.connected) {
            return "Connecting voice…".into();
        }
        let channel = self.voice.channel();
        let people = channel.map_or(0, |id| self.chat.in_voice(id).len());
        match call.and_then(|c| c.ping_ms) {
            Some(ms) => format!("{people} in voice, {ms} ms"),
            None => format!("{people} in voice"),
        }
    }

    /// Everyone in your voice channel.
    pub(super) fn render_people_in_voice(
        &self,
        seats: Seats,
        width: f32,
        height: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let people = self.chat.in_voice(self.voice.channel()?);
        let columns = seats.columns(width).min(people.len().max(1));
        let list = div()
            .id("people-in-voice")
            .debug_selector(|| "people-in-voice".into())
            .flex_none()
            // The first face starts where the text above it does.
            .ml(px(-(seats.cell - seats.avatar) / 2. + 2.))
            .w(px(columns as f32 * seats.cell + 1.))
            .max_h(px(height))
            .overflow_y_scroll()
            .flex()
            .flex_wrap()
            .children(
                people
                    .iter()
                    .map(|p| self.render_person(p, seats, window, cx)),
            );
        Some(list.into_any_element())
    }

    fn render_person(
        &self,
        person: &InVoice,
        seats: Seats,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = person.user.id;
        let is_me = self.chat.me_id() == Some(id);
        let speaking = person.speaking;
        let name = if is_me {
            "You".to_owned()
        } else {
            person.user.display_name.clone()
        };
        let mark = match &person.state {
            s if s.deafened => Some("headphones-off"),
            s if s.muted => Some("microphone-off"),
            _ => None,
        };

        let (before, now) = if speaking {
            (seats.avatar, seats.speaking)
        } else {
            (seats.speaking, seats.avatar)
        };
        let face = avatar_in_motion(id, now, seats.speaking);
        // Grow when starting to speak, and shrink back after it.
        let moves = before != now && (speaking || self.voice.spoke.contains(&id));
        let face = if moves {
            let change = ("speaks", id as u64 * 2 + u64::from(speaking));
            let animation = Animation::new(Duration::from_millis(180));
            face.with_animation(
                change,
                animation.with_easing(ease_out_quint()),
                move |face, done| face.size(px(before + (now - before) * done)),
            )
            .into_any_element()
        } else {
            face.into_any_element()
        };
        let ring = div()
            .rounded_full()
            .border(px(RING / 2.))
            .p(px(RING / 2.))
            .when(speaking, |d| {
                d.border_color(palette::accent()).bg(palette::night())
            })
            .child(face);

        let roomy = seats.cell == SEATS[0].cell;
        let live = self.render_live_mark(person, cx);
        let (live_below, live_over) = if roomy { (live, None) } else { (None, live) };
        // Beside a mark or, in a big channel, right next to other names.
        let mut room = seats.cell - 4.;
        room -= mark.map_or(0., |_| seats.name + 5.);
        room -= live_below.as_ref().map_or(0., |_| 45.);
        let name = shortened(&name, room, seats.name, FontWeight::BOLD, window);
        let label = div()
            .max_w_full()
            .h(px(20.))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(5.))
            .text_size(px(seats.name))
            .font_weight(FontWeight::BOLD)
            .child(div().flex_none().child(name))
            .children(mark.map(|mark| icon(mark, seats.name)))
            .children(live_below);

        let cell = div()
            .id(("in-voice", id as u64))
            .debug_selector(|| format!("person-{id}"))
            .relative()
            .flex_none()
            .w(px(seats.cell))
            .h(px(seats.row))
            .flex()
            .flex_col()
            .items_center()
            .justify_end()
            .child(ring)
            .children(live_over.map(|mark| div().absolute().bottom(px(17.)).child(mark)))
            .child(label);
        if is_me {
            return cell.into_any_element();
        }
        tip_on(cell.cursor_pointer(), "Change their volume")
            .on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_panel(Panel::Volume(id), cx);
            }))
            .children(self.render_volume(person, cx))
            .into_any_element()
    }

    /// How loud someone is for you, over their avatar.
    fn render_volume(&self, person: &InVoice, cx: &mut Context<Self>) -> Option<AnyElement> {
        let id = person.user.id;
        let (_, slider) = self.voice.volume.as_ref().filter(|(user, _)| *user == id)?;
        let percent = self.voice.settings.volumes.get(&id).unwrap_or(&1.0) * 100.0;
        let menu = floating()
            .debug_selector(|| "volume".into())
            .w(px(260.))
            .px(px(16.))
            .py(px(12.))
            .flex()
            .flex_col()
            .gap(px(4.))
            .text_size(px(14.))
            .font_weight(FontWeight::BOLD)
            .on_mouse_down_out(self.click_outside(Panel::Volume(id), cx))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(person.user.display_name.clone()),
                    )
                    .child(div().flex_none().child(format!("{percent:.0} %"))),
            )
            .child(Slider::new(slider));
        // Over everything else, and never outside of the window.
        let menu = anchored()
            .anchor(Corner::BottomLeft)
            .offset(point(px(0.), px(-6.)))
            .snap_to_window_with_margin(px(8.))
            .child(menu);
        Some(
            div()
                .absolute()
                .top_0()
                .left_0()
                .child(deferred(menu).with_priority(1))
                .into_any_element(),
        )
    }

    /// Microphone, headphones, sharing, settings, leaving.
    pub(super) fn render_call_buttons(&self, cx: &mut Context<Self>) -> Div {
        let Switches { muted, deafened } = self.voice.switches;
        let look = |on: bool| if on { Look::Light } else { Look::Dark };
        let (picture, tip) = if muted || deafened {
            ("microphone-off", "Unmute")
        } else {
            ("microphone", "Mute")
        };
        let microphone = round_button("mute", picture, tip, look(muted || deafened), BUTTON)
            .on_click(cx.listener(|this, _, _, cx| this.switch(Switches::toggle_mute, cx)));
        let (picture, tip) = if deafened {
            ("headphones-off", "Hear everyone again")
        } else {
            ("headphones", "Hear nobody, and mute yourself")
        };
        let headphones = round_button("deafen", picture, tip, look(deafened), BUTTON)
            .on_click(cx.listener(|this, _, _, cx| this.switch(Switches::toggle_deafen, cx)));
        let open = self.is_open(Panel::Audio);
        let tip = match open {
            false => "Push-to-talk, microphone level and filters",
            true => "",
        };
        let settings = round_button("voice-settings", "audio-settings", tip, look(open), BUTTON)
            .on_click(cx.listener(|this, _, _, cx| this.toggle_panel(Panel::Audio, cx)));
        let leave = round_button("leave-voice", "leave", "Leave voice", Look::Leave, BUTTON)
            .on_click(cx.listener(|this, _, _, cx| this.leave_voice(cx)));
        div()
            .debug_selector(|| "call-buttons".into())
            .flex_none()
            .flex()
            .gap(px(BUTTON_GAP))
            .child(microphone)
            .child(headphones)
            .child(self.render_share_button(BUTTON, cx))
            .child(settings)
            .child(leave)
    }

    /// While sharing: what your viewers get, and the way to end it.
    pub(super) fn render_sharing(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let title = &self.shared()?.title;
        let call = self.voice.call.as_ref();
        let viewers = call.and_then(|c| c.viewers.as_deref());
        let sending = call.and_then(|c| c.sending.as_ref());
        let text = super::stream::describe_sharing(title, sending, viewers);
        let watched_by: Vec<_> = viewers
            .unwrap_or_default()
            .iter()
            .map(|id| match self.chat.user(*id) {
                Some(user) => user.display_name.as_str(),
                None => "someone",
            })
            .collect();
        // The button and the number of viewers take the rest.
        let width = STRIP_WIDTH - if watched_by.is_empty() { 160. } else { 210. };
        let text = shortened(&text, width, 14., FontWeight::BOLD, window);
        let count = (!watched_by.is_empty()).then(|| {
            let count = div()
                .id("viewers")
                .debug_selector(|| "viewers".into())
                .flex_none()
                .flex()
                .items_center()
                .gap(px(5.))
                .child(icon("eye", 16.))
                .child(watched_by.len().to_string());
            tip_on(count, format!("Watched by {}", watched_by.join(", ")))
        });
        Some(
            strip()
                .debug_selector(|| "sharing".into())
                .max_w(px(STRIP_WIDTH))
                .children(count)
                .child(
                    div()
                        .debug_selector(|| "sending".into())
                        .mr(px(6.))
                        .child(text),
                )
                .child(
                    white(text_button("stop-share", "Stop sharing"))
                        .on_click(cx.listener(|this, _, _, cx| this.stop_share(cx))),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The app's first window: 1180×760.
    const COLUMN: f32 = 1180. - sidebar::WIDTH;

    fn everyone_fits(people: usize, scene: Scene) -> bool {
        let rows = people.div_ceil(scene.seats.columns(scene.people_width));
        rows as f32 * scene.seats.row <= scene.people_height
    }

    #[test]
    fn the_more_people_the_smaller_they_are() {
        let avatar = |people| Scene::new(people, COLUMN, 760., 0, 0, false).seats.avatar;
        assert_eq!([1, 4, 5].map(avatar), [76., 76., 76.]);
        assert_eq!([6, 14].map(avatar), [54., 54.]);
        assert_eq!([15, 30].map(avatar), [42., 42.]);
        // Even the whole server in one channel.
        for people in 1..=30 {
            let scene = Scene::new(people, COLUMN, 760., 0, 0, false);
            assert!(everyone_fits(people, scene), "{people}: {scene:?}");
        }
    }

    #[test]
    fn small_windows_keep_room_for_messages() {
        for width in [760., 900., 1180., 2560.] {
            for height in [480., 600., 760., 1440.] {
                for people in [1, 6, 30] {
                    let scene = Scene::new(people, width - sidebar::WIDTH, height, 0, 0, false);
                    let what = format!("{people} people in {width}×{height}: {scene:?}");
                    // Messages: the channel's name, two lines, the text field.
                    assert!(height - scene.height >= 48. + 60. + 70., "{what}");
                    assert!(scene.height <= 358., "{what}");
                    assert!(scene.people_height >= scene.seats.row, "{what}");
                    assert!(scene.people_width >= scene.seats.cell, "{what}");
                }
            }
        }
    }

    /// The seats stay as they are in windows with room beside them.
    #[test]
    fn a_new_stream_moves_nobody() {
        for people in 1..=30 {
            let scene = |streams| Scene::new(people, COLUMN, 760., 0, streams, false);
            for streams in 1..=5 {
                let (before, now) = (scene(0), scene(streams));
                assert_eq!(now.invitations, streams.min(3));
                assert_eq!((now.height, now.seats), (before.height, before.seats));
                assert_eq!(now.people_width, before.people_width);
            }
        }
        // The smallest window, while you share something, too.
        let scene = Scene::new(4, 760. - sidebar::WIDTH, 480., 1, 5, false);
        assert_eq!(scene.invitations, 1);
        assert!(480. - scene.height >= 130., "{scene:?}");
    }

    #[test]
    fn your_own_stream_takes_only_what_is_left() {
        let own = |window_height, streams| {
            let with = Scene::new(4, COLUMN, window_height, 1, streams, true);
            let without = Scene::new(4, COLUMN, window_height, 1, streams, false);
            let what = Scene {
                own_stream: 0.,
                ..with
            };
            assert_eq!(what, without, "it moves something");
            with.own_stream
        };
        assert_eq!([0, 1, 2].map(|streams| own(760., streams)), [118., 79., 0.]);
        assert_eq!(own(1080., 0), 118.);
        assert_eq!(own(480., 0), 0., "no room");
        assert_eq!(Scene::new(4, COLUMN, 760., 0, 0, false).own_stream, 0.);
    }

    #[test]
    fn strips_never_cover_people() {
        for width in [760., 1180., 2560.] {
            let scene = Scene::new(4, width - sidebar::WIDTH, 760., 2, 0, false);
            let taken = LEFT + scene.people_width + RIGHT;
            if !scene.stacked {
                assert!(taken + STRIP_WIDTH <= width - sidebar::WIDTH, "{scene:?}");
            }
        }
    }
}
