//! Being in a voice channel: ties the sound engine to the gateway. No UI.

use nerve_proto::{ChannelId, ClientEvent, ServerEvent, StreamInfo, UserId, VoiceEnd};
use nerve_voice::devices::AudioIo;
use nerve_voice::sounds::Sound;
use nerve_voice::stream::{Arriving, Mirror, Pictures, Sending, Share};
use nerve_voice::{Engine, Update, VoiceSettings};
use tokio::sync::mpsc;

use crate::client::{Api, Gateway};
use crate::state::Chat;

/// The microphone and speaker switches, which outlive a single call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Switches {
    pub muted: bool,
    pub deafened: bool,
}

impl Switches {
    /// Unmuting while deafened also brings the sound back, like on Discord.
    pub fn toggle_mute(&mut self) {
        if self.deafened {
            *self = Self::default();
        } else {
            self.muted = !self.muted;
        }
    }

    pub fn toggle_deafen(&mut self) {
        self.deafened = !self.deafened;
    }
}

/// Why a call is over, and what to do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    /// Worth trying again right away.
    Retry(String),
    /// Not without the user doing something.
    Stop(String),
}

pub struct Call {
    pub channel: ChannelId,
    engine: Engine,
    pub connected: bool,
    pub ping_ms: Option<u32>,
    /// Loudness of my microphone, dBFS.
    pub level_db: f32,
    /// What I share, if anything.
    pub sharing: Option<StreamInfo>,
    /// How that goes out, once it does.
    pub sending: Option<Sending>,
    /// Who watches it. `None`: the server is too old to say.
    pub viewers: Option<Vec<UserId>>,
    /// Whose shared screen I watch.
    pub watching: Option<UserId>,
    /// How that arrives, once it does.
    pub arriving: Option<Arriving>,
}

impl Call {
    /// Enter a voice channel. Feed the returned updates to [`Call::update`]
    /// and every gateway event (after applying it to `chat`) to [`Call::event`].
    #[allow(clippy::too_many_arguments)]
    pub fn join(
        runtime: &tokio::runtime::Handle,
        api: &Api,
        gateway: &Gateway,
        chat: &Chat,
        channel: ChannelId,
        switches: Switches,
        settings: VoiceSettings,
        io: Box<dyn AudioIo>,
    ) -> anyhow::Result<(Call, mpsc::UnboundedReceiver<Update>)> {
        let Switches { muted, deafened } = switches;
        let (engine, updates) = Engine::start(runtime, api.host(), settings, muted, deafened, io)?;
        gateway.send(ClientEvent::VoiceJoin {
            channel_id: channel,
            muted,
            deafened,
        });
        engine.set_people(chat.others_in_voice(channel));
        let call = Call {
            channel,
            engine,
            connected: false,
            ping_ms: None,
            level_db: -100.0,
            sharing: None,
            sending: None,
            viewers: None,
            watching: None,
            arriving: None,
        };
        Ok((call, updates))
    }

    /// Tell the server we're out, then hang up.
    pub fn leave(self, gateway: &Gateway) {
        gateway.send(ClientEvent::VoiceLeave);
    }

    pub fn set_switches(&self, switches: Switches, gateway: &Gateway) {
        let Switches { muted, deafened } = switches;
        self.engine.set_muted(muted);
        self.engine.set_deafened(deafened);
        gateway.send(ClientEvent::VoiceUpdate { muted, deafened });
    }

    /// Share a screen (`info` says what it is to the others), switch to
    /// another one, or stop (`None`).
    pub fn share(&mut self, share: Option<(Share, StreamInfo)>, gateway: &Gateway) {
        let (share, info) = share.unzip();
        self.engine.share(share);
        self.sharing = info.clone();
        self.sending = None;
        gateway.send(ClientEvent::VoiceStream { stream: info });
    }

    /// For tests: make WebRTC believe the network takes only this much.
    #[doc(hidden)]
    pub fn pretend_network(&self, bits_per_second: u64) {
        self.engine.pretend_network(bits_per_second);
    }

    /// Watch someone's shared screen, or stop (`None`).
    pub fn watch(&mut self, user: Option<UserId>) {
        if self.watching != user {
            self.arriving = None;
        }
        self.watching = user;
        self.engine.watch(user);
    }

    /// The newest picture of the screen being watched.
    pub fn pictures(&self) -> Pictures {
        self.engine.pictures()
    }

    /// What I share, for my own eyes.
    pub fn mirror(&self) -> Mirror {
        self.engine.mirror()
    }

    /// One of the app's own sounds, for you alone.
    pub fn play(&self, sound: Sound) {
        self.engine.play(sound);
    }

    pub fn set_settings(&self, settings: VoiceSettings) {
        self.engine.set_settings(settings);
    }

    pub fn set_key_held(&self, held: bool) {
        self.engine.set_key_held(held);
    }

    /// News from the sound engine. `Ok(Some(text))` is a hint for the user.
    pub fn update(&mut self, update: Update, gateway: &Gateway) -> Result<Option<String>, Ended> {
        match update {
            Update::Offer {
                id,
                sdp,
                tracks,
                sending,
            } => {
                gateway.send(ClientEvent::VoiceOffer {
                    id,
                    sdp,
                    tracks,
                    sending,
                });
            }
            Update::Speaking(speaking) => gateway.send(ClientEvent::VoiceSpeaking { speaking }),
            Update::Connected(connected) => self.connected = connected,
            Update::Ping { ms } => self.ping_ms = Some(ms),
            Update::Level(db) => self.level_db = db,
            Update::Problem(text) => return Ok(Some(text)),
            Update::ShareSilent(text) => {
                if let Some(info) = &mut self.sharing {
                    info.sound = false;
                    let stream = Some(info.clone());
                    gateway.send(ClientEvent::VoiceStream { stream });
                }
                return Ok(Some(text));
            }
            Update::ShareSending(sending) => {
                if self.sharing.is_some() && sending.fps > 0 {
                    self.sending = Some(sending);
                }
            }
            // Before the first picture there's nothing to tell; after it, "0"
            // says that the stream stands still.
            Update::ScreenArriving { user, arriving } => {
                if self.watching == Some(user) && (self.arriving.is_some() || arriving.fps > 0) {
                    self.arriving = Some(arriving);
                }
            }
            Update::ShareEnded(text) => {
                self.share(None, gateway);
                return Ok(Some(text));
            }
            Update::Failed(text) => return Err(Ended::Retry(text)),
        }
        Ok(None)
    }

    /// A gateway event, already applied to `chat`.
    pub fn event(&mut self, event: &ServerEvent, chat: &Chat) -> Result<(), Ended> {
        match event {
            ServerEvent::VoiceState { .. } | ServerEvent::VoiceLeft { .. } => {
                self.engine.set_people(chat.others_in_voice(self.channel));
            }
            ServerEvent::VoiceAnswer { id, sdp, port } => {
                self.engine.answer(*id, sdp.clone(), *port);
            }
            ServerEvent::VoiceViewers { viewers } => {
                self.engine.set_watched(!viewers.is_empty());
                if viewers.is_empty() {
                    self.sending = None;
                }
                self.viewers = Some(viewers.clone());
            }
            ServerEvent::VoiceEnded { reason } => return Err(explain(*reason)),
            _ => {}
        }
        Ok(())
    }
}

/// The push-to-talk name (see `nerve_voice::keys`) of a key as the window
/// reports it. `None` for keys that can't be used.
pub fn window_key(key: &str) -> Option<String> {
    let name = match key {
        "space" => "Space",
        "tab" => "Tab",
        "`" => "Grave",
        "-" => "Minus",
        "=" => "Equal",
        "[" => "LeftBracket",
        "]" => "RightBracket",
        "\\" => "BackSlash",
        ";" => "Semicolon",
        "'" => "Apostrophe",
        "," => "Comma",
        "." => "Dot",
        "/" => "Slash",
        "insert" => "Insert",
        "delete" => "Delete",
        "home" => "Home",
        "end" => "End",
        "pageup" => "PageUp",
        "pagedown" => "PageDown",
        _ => {
            let mut chars = key.chars();
            let first = chars.next()?;
            let rest = chars.as_str();
            return if rest.is_empty() && first.is_ascii_lowercase() {
                Some(first.to_ascii_uppercase().to_string())
            } else if rest.is_empty() && first.is_ascii_digit() {
                Some(format!("Key{first}"))
            } else if first == 'f' && rest.parse().is_ok_and(|n| (1..=20).contains(&n)) {
                Some(format!("F{rest}"))
            } else {
                None
            };
        }
    };
    Some(name.to_owned())
}

/// Whether a modifier key with this push-to-talk name is down. The window
/// can't tell left from right, so either side counts.
pub fn window_modifier(name: &str, ctrl: bool, alt: bool, shift: bool, cmd: bool) -> bool {
    match name {
        "LControl" | "RControl" => ctrl,
        "LAlt" | "RAlt" | "LOption" | "ROption" => alt,
        "LShift" | "RShift" => shift,
        "Command" | "RCommand" | "LMeta" | "RMeta" => cmd,
        _ => false,
    }
}

fn explain(reason: VoiceEnd) -> Ended {
    match reason {
        VoiceEnd::ConnectionLost => Ended::Retry("the voice connection was lost".into()),
        VoiceEnd::JoinedElsewhere => {
            Ended::Stop("You joined voice from another device, so this one left.".into())
        }
        VoiceEnd::NoSuchChannel => Ended::Stop("That voice channel no longer exists.".into()),
        VoiceEnd::NeverConnected => Ended::Stop(
            "Text works, but voice can't reach the server. Its UDP port is probably blocked: \
             it needs the same port number as the server address, for UDP too."
                .into(),
        ),
        VoiceEnd::Failed => Ended::Stop(
            "The server couldn't start voice. The app and server versions may not match.".into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_keys_have_push_to_talk_names() {
        assert_eq!(window_key("v").as_deref(), Some("V"));
        assert_eq!(window_key("7").as_deref(), Some("Key7"));
        assert_eq!(window_key("f13").as_deref(), Some("F13"));
        assert_eq!(window_key("f99"), None);
        assert_eq!(window_key("`").as_deref(), Some("Grave"));
        assert_eq!(window_key("ф"), None);
        assert_eq!(window_key("escape"), None, "cancels");
        assert!(window_modifier("RControl", true, false, false, false));
        assert!(!window_modifier("RControl", false, true, true, true));
    }

    #[test]
    fn unmuting_while_deafened_undeafens() {
        let mut s = Switches::default();
        s.toggle_deafen();
        assert!(s.deafened && !s.muted);
        s.toggle_mute();
        assert_eq!(s, Switches::default());
        s.toggle_mute();
        s.toggle_deafen();
        s.toggle_deafen();
        assert!(s.muted && !s.deafened, "deafening keeps the mute switch");
    }
}
