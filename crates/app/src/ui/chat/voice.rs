//! The voice part of the main screen: joining channels, the call panel and
//! voice settings.

use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, AppContext, Context, Div, Entity, FontWeight, InteractiveElement, IntoElement,
    KeyDownEvent, KeyUpEvent, ModifiersChangedEvent, MouseButton, NavigationDirection,
    ParentElement, StatefulInteractiveElement, Styled, div, px, relative,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::slider::{Slider, SliderEvent, SliderState, SliderValue};
use gpui_component::switch::Switch;
use gpui_component::{Selectable, Sizable};
use nerve_app::config;
use nerve_app::state::{Change, InVoice};
use nerve_app::voice::{Call, Ended, Switches, window_key, window_modifier};
use nerve_proto::{Channel, ChannelId, ServerEvent, UserId};
use nerve_voice::devices::SystemDevices;
use nerve_voice::gate::TalkMode;
use nerve_voice::stream::Quality;
use nerve_voice::{Update, VoiceSettings, keys};

use super::super::{Globals, avatar, palette};
use super::ChatView;
use super::stream::{SharePanel, Watching};

/// Give up on a call after this many failed attempts in a row.
const MAX_RETRIES: u32 = 5;
/// The settings' loudness meter and slider cover this range.
const METER_DB: std::ops::Range<f32> = -80.0..0.0;

pub struct VoiceUi {
    pub(super) call: Option<Call>,
    /// Counts calls, so late news about an old one is ignored.
    call_number: u64,
    /// In a call that broke off; join this channel again when possible.
    rejoin: Option<ChannelId>,
    retries: u32,
    switches: Switches,
    pub(super) settings: VoiceSettings,
    /// The settings panel, while open.
    panel: Option<Panel>,
    /// Whose volume slider is open.
    volume: Option<(UserId, Entity<SliderState>)>,
    /// Choosing what to share.
    pub(super) share_panel: Option<SharePanel>,
    pub(super) quality: Quality,
    /// Share the computer's sound along with the screen.
    pub(super) share_sound: bool,
    pub(super) watching: Option<Watching>,
    /// The watched stream fills the screen.
    pub(super) theater: bool,
}

struct Panel {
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
            share_panel: None,
            quality: Quality::FULL_HD_60,
            share_sound: true,
            watching: None,
            theater: false,
        }
    }

    /// Hang up without telling the server (it's signing out or unreachable).
    pub fn forget_call(&mut self) {
        self.call = None;
        self.rejoin = None;
        self.call_number += 1;
        self.share_panel = None;
        self.watching = None;
        self.theater = false;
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
    // ── Calls ───────────────────────────────────────────────────────────

    /// Apply a gateway event to the chat and the call.
    pub(super) fn apply_event(&mut self, event: ServerEvent, cx: &mut Context<Self>) -> Change {
        let change = self.chat.apply(event.clone());
        if let Some(call) = &self.voice.call
            && let Err(ended) = call.event(&event, &self.chat)
        {
            self.call_ended(ended, cx);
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

    fn join_voice(&mut self, channel: ChannelId, cx: &mut Context<Self>) {
        if self.voice.channel() != Some(channel) {
            self.voice.retries = 0;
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
            Update::Offer { .. } | Update::Speaking(_) => false,
            _ => true,
        };
        if update == Update::Connected(true) {
            self.voice.retries = 0;
        }
        match call.update(update, gateway) {
            Ok(None) => {}
            Ok(Some(hint)) => self.notify_error(hint, cx),
            Err(ended) => self.call_ended(ended, cx),
        }
        if redraw {
            cx.notify();
        }
    }

    fn call_ended(&mut self, ended: Ended, cx: &mut Context<Self>) {
        let channel = self.voice.channel();
        self.voice.forget_call();
        match ended {
            Ended::Stop(text) => self.notify_error(text, cx),
            Ended::Retry(text) if self.voice.retries >= MAX_RETRIES => {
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

    fn leave_voice(&mut self, cx: &mut Context<Self>) {
        if let (Some(call), Some(gateway)) = (self.voice.call.take(), &self.gateway) {
            call.leave(gateway);
        }
        self.voice.forget_call();
        cx.notify();
    }

    fn switch(&mut self, change: impl FnOnce(&mut Switches), cx: &mut Context<Self>) {
        change(&mut self.voice.switches);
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

    fn toggle_panel(&mut self, cx: &mut Context<Self>) {
        self.voice.panel = match self.voice.panel {
            Some(_) => None,
            None => {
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
                Some(Panel {
                    threshold,
                    choosing_key: false,
                })
            }
        };
        cx.notify();
    }

    fn toggle_volume(&mut self, user: UserId, cx: &mut Context<Self>) {
        if self.voice.volume.as_ref().is_some_and(|(u, _)| *u == user) {
            self.voice.volume = None;
            return cx.notify();
        }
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
        cx.notify();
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
        root.capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
            let key = event.keystroke.key.as_str();
            let name = window_key(key);
            if this.voice.panel.as_ref().is_some_and(|p| p.choosing_key) {
                if name.is_some() || key == "escape" {
                    this.key_chosen(name, cx);
                }
                cx.stop_propagation();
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

    pub(super) fn render_voice_channel(
        &self,
        channel: &Channel,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = channel.id;
        let here = self.voice.channel() == Some(id);
        let people = self.chat.in_voice(id);
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .id(("voice-channel", id as u64))
                    .mx_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_sm()
                    .cursor_pointer()
                    .text_color(if here {
                        palette::text()
                    } else {
                        palette::muted()
                    })
                    .hover(|d| d.bg(palette::hover()).text_color(palette::text()))
                    .child(
                        div()
                            .w(px(18.))
                            .flex_none()
                            .text_center()
                            .text_color(if here {
                                palette::online()
                            } else {
                                palette::faint()
                            })
                            .child("◖"),
                    )
                    .child(div().truncate().child(channel.name.clone()))
                    .on_click(cx.listener(move |this, _, _, cx| this.join_voice(id, cx))),
            )
            .children(people.iter().map(|p| self.render_in_voice(p, cx)))
            .into_any_element()
    }

    fn render_in_voice(&self, person: &InVoice, cx: &mut Context<Self>) -> AnyElement {
        let id = person.user.id;
        let is_me = self.chat.me_id() == Some(id);
        let mark = match &person.state {
            s if s.deafened => "deafened",
            s if s.muted => "muted",
            _ => "",
        };
        let slider = self
            .voice
            .volume
            .as_ref()
            .filter(|(user, _)| *user == id)
            .map(|(_, slider)| slider.clone());
        let percent = self.voice.settings.volumes.get(&id).unwrap_or(&1.0) * 100.0;
        div()
            .ml(px(34.))
            .mr_2()
            .flex()
            .flex_col()
            .child(
                div()
                    .id(("in-voice", id as u64))
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_sm()
                    .text_color(if person.speaking {
                        palette::text()
                    } else {
                        palette::muted()
                    })
                    .child(
                        // The ring is always there, so nothing moves when
                        // someone starts to speak.
                        div()
                            .flex_none()
                            .rounded_full()
                            .border_2()
                            .border_color(if person.speaking {
                                palette::online()
                            } else {
                                palette::sidebar()
                            })
                            .child(avatar(id, &person.user.display_name, 20.)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(person.user.display_name.clone()),
                    )
                    .children(self.render_live_mark(person, cx))
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(palette::faint())
                            .child(mark),
                    )
                    .when(!is_me, |d| {
                        d.cursor_pointer()
                            .hover(|d| d.bg(palette::hover()))
                            .on_click(cx.listener(move |this, _, _, cx| this.toggle_volume(id, cx)))
                    }),
            )
            .when_some(slider, |d, slider| {
                d.child(
                    div()
                        .px_2()
                        .pb_2()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_xs()
                        .text_color(palette::muted())
                        .child(div().flex_1().child(Slider::new(&slider)))
                        .child(format!("{percent:.0} %")),
                )
            })
            .into_any_element()
    }

    /// The panel above your name while you're in a voice channel.
    pub(super) fn render_call(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let channel = self.voice.channel()?;
        let name = self.chat.channel(channel).map(|c| c.name.clone());
        let connected = self.voice.call.as_ref().is_some_and(|c| c.connected);
        let ping = self.voice.call.as_ref().and_then(|c| c.ping_ms);
        let (color, status) = match (connected, ping) {
            (true, Some(ms)) => (palette::online(), format!("Voice connected · {ms} ms")),
            (true, None) => (palette::online(), "Voice connected".into()),
            (false, _) => (palette::owner(), "Connecting voice…".into()),
        };
        let Switches { muted, deafened } = self.voice.switches;
        Some(
            div()
                .px_3()
                .py_2()
                .flex()
                .flex_col()
                .gap_2()
                .bg(palette::panel())
                .border_b_1()
                .border_color(palette::border())
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(color)
                                .child(status),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(palette::muted())
                                .truncate()
                                .children(name),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .child(
                            Button::new("mute")
                                .xsmall()
                                .label(if muted || deafened { "Unmute" } else { "Mute" })
                                .selected(muted || deafened)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.switch(Switches::toggle_mute, cx)
                                })),
                        )
                        .child(
                            Button::new("deafen")
                                .xsmall()
                                .label(if deafened { "Undeafen" } else { "Deafen" })
                                .selected(deafened)
                                .tooltip("Hear nobody, and mute yourself")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.switch(Switches::toggle_deafen, cx)
                                })),
                        )
                        .child(
                            Button::new("leave-voice")
                                .xsmall()
                                .danger()
                                .label("Leave")
                                .on_click(cx.listener(|this, _, _, cx| this.leave_voice(cx))),
                        )
                        .child(
                            Button::new("voice-settings")
                                .ghost()
                                .xsmall()
                                .label("Audio")
                                .selected(self.voice.panel.is_some())
                                .tooltip("Push-to-talk, microphone level and filters")
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_panel(cx))),
                        ),
                )
                .child(self.render_share_button(cx)),
        )
    }

    pub(super) fn render_voice_settings(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        self.voice.channel()?; // the meter needs a running call
        let panel = self.voice.panel.as_ref()?;
        let settings = &self.voice.settings;
        let push = settings.mode == TalkMode::PushToTalk;
        let mode = |name, label, mode, cx: &mut Context<Self>| {
            Button::new(name)
                .xsmall()
                .flex_1()
                .label(label)
                .when(settings.mode == mode, |b| b.primary())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.change_settings(|s| s.mode = mode, cx);
                }))
        };
        let filter = |name,
                      label: &'static str,
                      on: bool,
                      set: fn(&mut VoiceSettings, bool),
                      cx: &mut Context<Self>| {
            Switch::new(name)
                .small()
                .label(label)
                .checked(on)
                .on_click(cx.listener(move |this, on: &bool, _, cx| {
                    let on = *on;
                    this.change_settings(|s| set(s, on), cx);
                }))
        };
        let hint = |text: &'static str| {
            div()
                .text_xs()
                .text_color(palette::faint())
                .whitespace_normal()
                .child(text)
        };
        let level = self.voice.call.as_ref().map_or(-100.0, |c| c.level_db);
        let filled = (level - METER_DB.start) / (METER_DB.end - METER_DB.start);
        let meter_color = if push || level >= settings.threshold_db {
            palette::online()
        } else {
            palette::faint()
        };
        Some(
            div()
                .p_3()
                .flex()
                .flex_col()
                .gap_2()
                .bg(palette::panel())
                .border_t_1()
                .border_b_1()
                .border_color(palette::border())
                .text_sm()
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .child(mode("by-voice", "By voice", TalkMode::VoiceActivity, cx))
                        .child(mode("by-key", "Push to talk", TalkMode::PushToTalk, cx)),
                )
                .when(push, |d| {
                    let label = if panel.choosing_key {
                        "Press a key… (Esc cancels)".into()
                    } else {
                        format!("Key: {}", keys::label(&settings.key))
                    };
                    d.child(
                        Button::new("choose-key")
                            .small()
                            .label(label)
                            .tooltip("Click, then press the new key")
                            .on_click(cx.listener(|this, _, _, cx| this.choose_key(cx))),
                    )
                    .children(keys::advice().map(hint))
                })
                .when(!push, |d| {
                    d.child(hint("Sends when the bar passes the slider:"))
                        .child(Slider::new(&panel.threshold))
                })
                .child(
                    div()
                        .h(px(6.))
                        .w_full()
                        .rounded_full()
                        .bg(palette::bg())
                        .child(
                            div()
                                .h_full()
                                .rounded_full()
                                .bg(meter_color)
                                .w(relative(filled.clamp(0.0, 1.0))),
                        ),
                )
                .child(filter(
                    "echo",
                    "Echo cancellation",
                    settings.echo_cancellation,
                    |s, on| s.echo_cancellation = on,
                    cx,
                ))
                .child(filter(
                    "noise",
                    "Noise suppression",
                    settings.noise_suppression,
                    |s, on| s.noise_suppression = on,
                    cx,
                ))
                .child(filter(
                    "gain",
                    "Automatic volume",
                    settings.auto_gain,
                    |s, on| s.auto_gain = on,
                    cx,
                )),
        )
    }
}
