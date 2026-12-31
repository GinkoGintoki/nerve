//! The voice part of the main screen: joining channels and voice settings.

use std::collections::HashSet;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, AppContext, Context, Div, Entity, FontWeight, InteractiveElement, IntoElement,
    KeyDownEvent, KeyUpEvent, ModifiersChangedEvent, MouseButton, NavigationDirection,
    ParentElement, StatefulInteractiveElement, Styled, div, px, relative,
};
use gpui_component::slider::{Slider, SliderEvent, SliderState, SliderValue};
use nerve_app::state::Change;
use nerve_app::voice::{Call, Ended, Switches, window_key, window_modifier};
use nerve_app::{config, sounds};
use nerve_proto::{ChannelId, ServerEvent, UserId};
use nerve_voice::devices::SystemDevices;
use nerve_voice::gate::TalkMode;
use nerve_voice::sounds::{Player, Sound};
use nerve_voice::stream::Quality;
use nerve_voice::{NoiseSuppression, Update, VoiceSettings, keys};

use super::super::widgets::{
    Look, choice, choices, floating, remark, round_button, switch_row, tip_on,
};
use super::super::{Globals, palette};
use super::stream::{Own, SharePanel, Watching};
use super::{ChatView, Panel, Place};

/// Give up on a call after this many failed attempts in a row.
const MAX_RETRIES: u32 = 5;
/// The settings' loudness meter and slider cover this range.
const METER_DB: std::ops::Range<f32> = -80.0..0.0;
/// Many messages in a row make one sound in this time.
const BETWEEN_MESSAGES: Duration = Duration::from_secs(1);

pub struct VoiceUi {
    pub(super) call: Option<Call>,
    /// Counts calls, so late news about an old one is ignored.
    call_number: u64,
    /// In a call that broke off; join this channel again when possible.
    rejoin: Option<ChannelId>,
    retries: u32,
    pub(super) switches: Switches,
    pub(super) settings: VoiceSettings,
    /// The settings panel, while open.
    pub(super) panel: Option<AudioPanel>,
    /// Whose volume slider is open.
    pub(super) volume: Option<(UserId, Entity<SliderState>)>,
    /// Who has said something in this call.
    pub(super) spoke: HashSet<UserId>,
    /// Choosing what to share.
    pub(super) share_panel: Option<SharePanel>,
    pub(super) quality: Quality,
    /// Share the computer's sound along with the screen.
    pub(super) share_sound: bool,
    pub(super) watching: Option<Watching>,
    /// What you share, to look at yourself.
    pub(super) own: Option<Own>,
    #[cfg(test)]
    pub(super) pretended_share: Option<nerve_proto::StreamInfo>,
    #[cfg(test)]
    pub(super) pretended_arriving: Option<nerve_voice::stream::Arriving>,
    /// The watched stream fills the screen.
    pub(super) theater: bool,
    /// How long the buttons over it stay.
    pub(super) theater_bar_until: Option<Instant>,
    /// You chose to join: say so once the call is connected. Joining again
    /// after a broken connection is silent.
    announce: bool,
    /// Plays a sound while there's no call.
    pub(super) play_alone: Rc<dyn Fn(Sound)>,
    message_sound_at: Option<Instant>,
    /// Someone wrote here while a stream hid the text channel.
    pub(super) unseen: bool,
}

pub struct AudioPanel {
    threshold: Entity<SliderState>,
    /// Waiting for a key press to become the push-to-talk key.
    choosing_key: bool,
}

impl VoiceUi {
    pub fn new(cx: &Context<ChatView>) -> Self {
        Self {
            call: None,
            call_number: 0,
            rejoin: None,
            retries: 0,
            switches: Switches::default(),
            settings: config::load_voice(&cx.global::<Globals>().config_dir),
            panel: None,
            volume: None,
            spoke: HashSet::new(),
            share_panel: None,
            quality: Quality::FULL_HD_60,
            share_sound: true,
            watching: None,
            own: None,
            #[cfg(test)]
            pretended_share: None,
            #[cfg(test)]
            pretended_arriving: None,
            theater: false,
            theater_bar_until: None,
            announce: false,
            play_alone: {
                let player = Player::default();
                Rc::new(move |sound| player.play(sound))
            },
            message_sound_at: None,
            unseen: false,
        }
    }

    /// Hang up without telling the server (it's signing out or unreachable).
    pub fn forget_call(&mut self) {
        self.call = None;
        self.rejoin = None;
        self.call_number += 1;
        self.spoke.clear();
        self.share_panel = None;
        self.watching = None;
        self.own = None;
    }

    /// As if the last message had come long ago.
    #[cfg(test)]
    pub(super) fn forget_message_sound(&mut self) {
        self.message_sound_at = None;
    }

    /// In this channel as far as the window knows, without a real call.
    #[cfg(test)]
    pub(super) fn pretend_in(&mut self, channel: ChannelId) {
        self.rejoin = Some(channel);
    }

    pub(super) fn channel(&self) -> Option<ChannelId> {
        self.call.as_ref().map(|c| c.channel).or(self.rejoin)
    }
}

impl ChatView {
    // ── Sounds ──────────────────────────────────────────────────────────

    fn play(&self, sound: Sound) {
        let settings = &self.voice.settings;
        let wanted = match sound {
            Sound::Message => settings.message_sound,
            _ => settings.sounds,
        };
        if !wanted {
            return;
        }
        match &self.voice.call {
            // Echo cancellation must know what the microphone hears.
            Some(call) => call.play(sound),
            None => (self.voice.play_alone)(sound),
        }
    }

    /// Before the event is applied.
    fn sound_of(&mut self, event: &ServerEvent) -> Option<Sound> {
        let ServerEvent::MessageCreated { message, .. } = event else {
            return sounds::of_event(event, &self.chat, self.voice.channel());
        };
        let visible = self.in_front && self.composer_shown;
        let reading = self.current.filter(|_| visible);
        let recent = self.voice.message_sound_at;
        if !sounds::announces(message, &self.chat, reading)
            || recent.is_some_and(|at| at.elapsed() < BETWEEN_MESSAGES)
        {
            return None;
        }
        self.voice.message_sound_at = Some(Instant::now());
        Some(Sound::Message)
    }

    /// Whether new messages make a sound; next to the list of people.
    pub(super) fn render_bell(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (picture, tip) = if self.voice.settings.message_sound {
            ("bell", "New messages make a sound")
        } else {
            ("bell-off", "New messages are silent")
        };
        round_button("message-sound", picture, tip, Look::Plain, 40.).on_click(cx.listener(
            |this, _, _, cx| {
                this.change_settings(|s| s.message_sound = !s.message_sound, cx);
                this.play(Sound::Message);
            },
        ))
    }

    // ── Calls ───────────────────────────────────────────────────────────

    /// Apply a gateway event to the chat and the call.
    pub(super) fn apply_event(&mut self, event: ServerEvent, cx: &mut Context<Self>) -> Change {
        if let Some(sound) = self.sound_of(&event) {
            self.play(sound);
        }
        if let ServerEvent::MessageCreated { message, .. } = &event {
            let here = self.current == Some(message.channel_id);
            let others = sounds::announces(message, &self.chat, None);
            self.voice.unseen |= here && others && !self.composer_shown;
        }
        if let ServerEvent::MessageCreated { message, nonce } = &event
            && let Some(nonce) = nonce
        {
            self.has_arrived(nonce, Some(message));
        }
        let change = self.chat.apply(event.clone());
        if change == Change::Everything {
            self.retry_faces();
        }
        if matches!(change, Change::Everything | Change::Members) {
            self.update_faces(cx);
        }
        if let Some(call) = &mut self.voice.call
            && let Err(ended) = call.event(&event, &self.chat)
        {
            self.call_ended(ended, cx);
        }
        if let Some(channel) = self.voice.channel() {
            let people = self.chat.in_voice(channel);
            let speaking = people.iter().filter(|p| p.speaking);
            self.voice.spoke.extend(speaking.map(|p| p.user.id));
        }
        self.check_watching(cx);
        change
    }

    /// The gateway dropped, and with it our place in the voice channel.
    pub(super) fn voice_gateway_lost(&mut self) {
        let channel = self.voice.channel();
        self.voice.forget_call();
        self.voice.rejoin = channel;
    }

    pub(super) fn voice_gateway_back(&mut self, cx: &mut Context<Self>) {
        if let Some(channel) = self.voice.rejoin
            && self.voice.call.is_none()
        {
            self.start_call(channel, cx);
        }
    }

    pub(super) fn join_voice(&mut self, channel: ChannelId, cx: &mut Context<Self>) {
        if self.voice.channel() != Some(channel) {
            self.close_panels();
            self.voice.retries = 0;
            self.voice.announce = true;
            self.start_call(channel, cx);
        }
    }

    fn start_call(&mut self, channel: ChannelId, cx: &mut Context<Self>) {
        self.voice.forget_call();
        let Some(gateway) = &self.gateway else { return };
        let runtime = cx.global::<Globals>().runtime.clone();
        let joined = Call::join(
            &runtime,
            &self.api,
            gateway,
            &self.chat,
            channel,
            self.voice.switches,
            self.voice.settings.clone(),
            Box::new(SystemDevices),
        );
        let (call, mut updates) = match joined {
            Ok(joined) => joined,
            Err(err) => return self.notify_error(format!("Can't start voice: {err:#}"), cx),
        };
        self.voice.call = Some(call);
        let number = self.voice.call_number;
        cx.spawn(async move |this, cx| {
            while let Some(update) = updates.recv().await {
                let current = this.update(cx, |this, cx| {
                    let current = this.voice.call_number == number;
                    if current {
                        this.call_update(update, cx);
                    }
                    current
                });
                if !current.unwrap_or(false) {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn call_update(&mut self, update: Update, cx: &mut Context<Self>) {
        let (Some(call), Some(gateway)) = (&mut self.voice.call, &self.gateway) else {
            return;
        };
        // The loudness changes constantly but only shows in the settings.
        let redraw = match &update {
            Update::Level(_) => self.voice.panel.is_some(),
            Update::Ping { ms } => call.ping_ms != Some(*ms),
            Update::ScreenArriving { arriving, .. } => call.arriving.as_ref() != Some(arriving),
            Update::Offer { .. } | Update::Speaking(_) => false,
            _ => true,
        };
        let by_key = self.voice.settings.mode == TalkMode::PushToTalk;
        let sound = match update {
            Update::Connected(true) => {
                self.voice.retries = 0;
                std::mem::take(&mut self.voice.announce).then_some(Sound::Joined)
            }
            Update::Speaking(true) if by_key => Some(Sound::TalkKeyDown),
            Update::Speaking(false) if by_key => Some(Sound::TalkKeyUp),
            _ => None,
        };
        match call.update(update, gateway) {
            Ok(None) => {}
            Ok(Some(hint)) => self.notify_error(hint, cx),
            Err(ended) => self.call_ended(ended, cx),
        }
        self.check_own(cx);
        if let Some(sound) = sound {
            self.play(sound);
        }
        if redraw {
            cx.notify();
        }
    }

    fn call_ended(&mut self, ended: Ended, cx: &mut Context<Self>) {
        let channel = self.voice.channel();
        self.voice.forget_call();
        match ended {
            Ended::Stop(text) => {
                self.play(Sound::Left);
                self.notify_error(text, cx);
            }
            Ended::Retry(text) if self.voice.retries >= MAX_RETRIES => {
                self.play(Sound::Left);
                self.notify_error(format!("Left voice: {text}."), cx);
                if let Some(gateway) = &self.gateway {
                    gateway.send(nerve_proto::ClientEvent::VoiceLeave);
                }
            }
            Ended::Retry(text) => {
                log::warn!("voice: {text}; joining again");
                self.voice.retries += 1;
                self.voice.rejoin = channel;
                let number = self.voice.call_number;
                let wait = Duration::from_secs(self.voice.retries as u64);
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(wait).await;
                    let _ = this.update(cx, |this, cx| {
                        if this.voice.call_number == number {
                            this.voice_gateway_back(cx);
                        }
                    });
                })
                .detach();
            }
        }
        cx.notify();
    }

    pub(super) fn leave_voice(&mut self, cx: &mut Context<Self>) {
        if let (Some(call), Some(gateway)) = (self.voice.call.take(), &self.gateway) {
            call.leave(gateway);
        }
        self.close_panels();
        self.voice.forget_call();
        self.play(Sound::Left);
        cx.notify();
    }

    pub(super) fn switch(&mut self, change: impl FnOnce(&mut Switches), cx: &mut Context<Self>) {
        let was = self.voice.switches;
        change(&mut self.voice.switches);
        if let Some(sound) = sounds::of_switches(was, self.voice.switches) {
            self.play(sound);
        }
        if let (Some(call), Some(gateway)) = (&self.voice.call, &self.gateway) {
            call.set_switches(self.voice.switches, gateway);
        }
        cx.notify();
    }

    // ── Settings ────────────────────────────────────────────────────────

    pub(super) fn change_settings(
        &mut self,
        change: impl FnOnce(&mut VoiceSettings),
        cx: &mut Context<Self>,
    ) {
        change(&mut self.voice.settings);
        if let Some(call) = &self.voice.call {
            call.set_settings(self.voice.settings.clone());
        }
        let dir = &cx.global::<Globals>().config_dir;
        if let Err(err) = config::save_voice(dir, &self.voice.settings) {
            log::warn!("couldn't save the voice settings: {err}");
        }
        cx.notify();
    }

    pub(super) fn open_audio_panel(&mut self, cx: &mut Context<Self>) {
        let threshold = cx.new(|_| {
            SliderState::new()
                .min(METER_DB.start)
                .max(METER_DB.end)
                .default_value(self.voice.settings.threshold_db)
        });
        cx.subscribe(&threshold, |this, _, event, cx| {
            let SliderEvent::Change(SliderValue::Single(db)) = *event else {
                return;
            };
            this.change_settings(|s| s.threshold_db = db, cx);
        })
        .detach();
        self.voice.panel = Some(AudioPanel {
            threshold,
            choosing_key: false,
        });
    }

    pub(super) fn open_volume(&mut self, user: UserId, cx: &mut Context<Self>) {
        let now = self.voice.settings.volumes.get(&user).unwrap_or(&1.0) * 100.0;
        let slider = cx.new(|_| SliderState::new().max(200.).step(5.).default_value(now));
        cx.subscribe(&slider, move |this, _, event, cx| {
            let SliderEvent::Change(SliderValue::Single(percent)) = *event else {
                return;
            };
            this.change_settings(
                |s| {
                    s.volumes.insert(user, percent / 100.0);
                },
                cx,
            );
        })
        .detach();
        self.voice.volume = Some((user, slider));
    }

    fn choose_key(&mut self, cx: &mut Context<Self>) {
        let Some(panel) = &mut self.voice.panel else {
            return;
        };
        panel.choosing_key = true;
        cx.notify();
        // Reading the keyboard directly also tells left from right. Where
        // that isn't possible, the window's own key events do (below).
        let pressed = cx.background_executor().spawn(async {
            let mut reader = keys::KeyReader::without_asking();
            let end = Instant::now() + Duration::from_secs(10);
            while reader.works() && Instant::now() < end {
                if let Some(key) = reader.held().into_iter().next() {
                    return Some(key);
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            None
        });
        cx.spawn(async move |this, cx| {
            if let Some(key) = pressed.await {
                let _ = this.update(cx, |this, cx| this.key_chosen(Some(key), cx));
            }
        })
        .detach();
    }

    /// `None` cancels.
    fn key_chosen(&mut self, key: Option<String>, cx: &mut Context<Self>) {
        let Some(panel) = self.voice.panel.as_mut().filter(|p| p.choosing_key) else {
            return;
        };
        panel.choosing_key = false;
        if let Some(key) = key.filter(|k| k != "Escape") {
            self.change_settings(|s| s.key = key, cx);
        }
        cx.notify();
    }

    /// Watch this window's own keys, for systems where the push-to-talk key
    /// can't be read system-wide, and for choosing that key.
    pub(super) fn with_voice_keys(&self, root: Div, cx: &mut Context<Self>) -> Div {
        root.capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
            let key = event.keystroke.key.as_str();
            let name = window_key(key);
            if this.voice.panel.as_ref().is_some_and(|p| p.choosing_key) {
                if name.is_some() || key == "escape" {
                    this.key_chosen(name, cx);
                }
                cx.stop_propagation();
            } else if key == "escape"
                && (this.stop_naming(window, cx) || this.close_picture(window, cx))
            {
                cx.stop_propagation();
            } else if this.views_picture() && matches!(key, "left" | "right") {
                cx.stop_propagation();
                this.view_next(if key == "left" { -1 } else { 1 }, cx);
            } else if key == "c" && event.keystroke.modifiers.secondary() && this.views_picture() {
                cx.stop_propagation();
                this.copy_viewed(cx);
            } else if key == "escape" && this.close_panels() {
                cx.stop_propagation();
                cx.notify();
            } else if key == "escape" && this.theater() {
                cx.stop_propagation();
                this.toggle_theater(window, cx);
            } else if name.as_ref() == Some(&this.voice.settings.key) {
                this.window_key_held(true);
            }
        }))
        .capture_key_up(cx.listener(|this, event: &KeyUpEvent, _, _| {
            if window_key(&event.keystroke.key).as_ref() == Some(&this.voice.settings.key) {
                this.window_key_held(false);
            }
        }))
        .on_modifiers_changed(cx.listener(|this, event: &ModifiersChangedEvent, _, _| {
            let m = event.modifiers;
            let key = &this.voice.settings.key;
            // Only for modifier keys; others are handled above.
            if window_modifier(key, true, true, true, true) {
                let held = window_modifier(key, m.control, m.alt, m.shift, m.platform);
                this.window_key_held(held);
            }
        }))
        .when(cfg!(target_os = "windows"), |d| {
            d.on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Back),
                cx.listener(|this, _, _, cx| this.key_chosen(Some("Mouse4".into()), cx)),
            )
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Forward),
                cx.listener(|this, _, _, cx| this.key_chosen(Some("Mouse5".into()), cx)),
            )
        })
    }

    fn window_key_held(&self, held: bool) {
        if let Some(call) = &self.voice.call {
            call.set_key_held(held);
        }
    }

    // ── Rendering ───────────────────────────────────────────────────────

    /// How much is done about noise in your microphone.
    fn noise_choices(&self, cx: &mut Context<Self>) -> Div {
        use NoiseSuppression::{Off, Standard, Strong};
        let chosen = self.voice.settings.noise_suppression;
        let levels = [
            ("noise-off", "Off", Off, "Sends everything"),
            (
                "noise-standard",
                "Standard",
                Standard,
                "Removes steady noise, such as a fan",
            ),
            (
                "noise-strong",
                "Strong",
                Strong,
                "Leaves only voices: also removes keyboards and mice",
            ),
        ];
        let levels = levels.map(|(name, label, noise, tip)| {
            let button = choice(name, label, chosen == noise)
                .flex_none()
                .h(px(32.))
                .px(px(9.))
                .rounded(px(9.))
                .text_size(px(14.));
            tip_on(button, tip).on_click(cx.listener(move |this, _, _, cx| {
                this.change_settings(|s| s.noise_suppression = noise, cx);
            }))
        });
        div()
            .min_h(px(44.))
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .min_w_0()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Noise suppression"),
            )
            .child(
                choices()
                    .flex_none()
                    .p(px(3.))
                    .rounded(px(12.))
                    .gap(px(2.))
                    .children(levels),
            )
    }

    /// How you're heard: by voice or by key, how loud, which filters.
    pub(super) fn render_voice_settings(
        &self,
        place: Place,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        self.voice.channel()?; // the meter needs a running call
        let panel = self.voice.panel.as_ref()?;
        let settings = &self.voice.settings;
        let push = settings.mode == TalkMode::PushToTalk;
        let mode = |name, label, mode, cx: &mut Context<Self>| {
            choice(name, label, settings.mode == mode).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.change_settings(|s| s.mode = mode, cx);
                },
            ))
        };
        let filter = |name,
                      label: &'static str,
                      on: bool,
                      set: fn(&mut VoiceSettings, bool),
                      cx: &mut Context<Self>| {
            switch_row(name, label, None, on).on_click(cx.listener(move |this, _, _, cx| {
                this.change_settings(|s| set(s, !on), cx);
            }))
        };

        let level = self.voice.call.as_ref().map_or(-100.0, |c| c.level_db);
        let filled = (level - METER_DB.start) / (METER_DB.end - METER_DB.start);
        let heard = push || level >= settings.threshold_db;
        let meter = div()
            .relative()
            .h(px(24.))
            .child(
                div()
                    .absolute()
                    .top(px(8.))
                    .left_0()
                    .right_0()
                    .h(px(8.))
                    .rounded_full()
                    .overflow_hidden()
                    .bg(palette::sidebar())
                    .child(
                        div()
                            .h_full()
                            .rounded_full()
                            .bg(if heard {
                                palette::accent()
                            } else {
                                palette::muted()
                            })
                            .w(relative(filled.clamp(0.0, 1.0))),
                    ),
            )
            // The slider lies on the meter: only its handle can be seen.
            .when(!push, |d| {
                let clear = gpui::transparent_black();
                let slider = Slider::new(&panel.threshold).bg(clear);
                d.child(div().absolute().inset_0().child(slider))
            });

        let how = if push {
            let label = if panel.choosing_key {
                "Press a key… (Esc cancels)".into()
            } else {
                format!("Key: {}", keys::label(&settings.key))
            };
            let button = div()
                .id("choose-key")
                .flex_none()
                .h(px(40.))
                .px(px(16.))
                .rounded(px(13.))
                .bg(palette::chosen())
                .flex()
                .items_center()
                .text_color(gpui::white())
                .font_weight(FontWeight::BOLD)
                .cursor_pointer()
                .hover(|d| d.bg(palette::border()));
            div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(6.))
                .child(
                    tip_on(button, "Click, then press the new key")
                        .child(label)
                        .on_click(cx.listener(|this, _, _, cx| this.choose_key(cx))),
                )
                .children(keys::advice().map(remark))
        } else {
            div()
                .text_size(px(14.))
                .text_color(palette::soft())
                .child("Sends when the bar passes the slider")
        };

        let filters = div()
            .flex()
            .flex_col()
            .child(filter(
                "echo",
                "Echo cancellation",
                settings.echo_cancellation,
                |s, on| s.echo_cancellation = on,
                cx,
            ))
            .child(self.noise_choices(cx))
            .child(filter(
                "gain",
                "Automatic volume",
                settings.auto_gain,
                |s, on| s.auto_gain = on,
                cx,
            ))
            .child(filter(
                "sounds",
                "Sounds for mute, joining and streams",
                settings.sounds,
                |s, on| s.sounds = on,
                cx,
            ));

        let content = div()
            .id("audio-settings")
            .min_h_0()
            .overflow_y_scroll()
            .pr(px(20.))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                choices()
                    .flex_none()
                    .child(mode("by-voice", "By voice", TalkMode::VoiceActivity, cx))
                    .child(mode("by-key", "Push to talk", TalkMode::PushToTalk, cx)),
            )
            .child(how.flex_none())
            .child(meter.flex_none())
            .child(filters.flex_none());
        let panel = place
            .put(floating())
            .debug_selector(|| "audio-panel".into())
            .w(px(400.))
            .pt(px(12.))
            .pb(px(12.))
            .pl(px(20.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .on_mouse_down_out(self.click_outside(Panel::Audio, cx))
            .child(self.panel_title("Audio".into(), Panel::Audio, cx))
            .child(content);
        Some(panel.into_any_element())
    }
}
