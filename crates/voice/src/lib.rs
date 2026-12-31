//! Voice and screen sharing for the Nerve app: microphone → clean-up → gate →
//! Opus → server, and everyone else's sound → mixer → speakers. Shared screens
//! go out as H.264 video with stereo sound; a watched one comes back as
//! [`stream::Picture`]s.
//!
//! [`Engine`] is one visit to a voice channel. It knows nothing about the
//! gateway: it hands out [`Update::Offer`]s to send and is given the answers.

mod connection;
pub mod desktop;
pub mod devices;
pub mod encoder;
pub mod gate;
pub mod keys;
pub mod mixer;
mod processing;
mod room;
pub mod sounds;
pub mod stream;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc as std_mpsc};

use nerve_proto::{OutgoingTrack, UserId, VoiceTrack};
use serde::{Deserialize, Deserializer, Serialize};
use tokio::sync::mpsc;

use devices::{AudioIo, Playback};
use gate::TalkMode;

/// Everything inside runs at 48 kHz, in frames of 10 ms, as WebRTC does.
pub const RATE: u32 = 48_000;
pub const FRAME: usize = 480;

/// What is done about noise in your microphone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoiseSuppression {
    Off,
    /// WebRTC's: takes out even noise such as a fan, and costs nothing.
    Standard,
    /// A neural network that leaves nothing but voices: also takes out
    /// keyboards and mice. Costs about a tenth of one processor core while
    /// you talk, and delays your voice by 30 ms.
    #[default]
    Strong,
}

/// Up to version 0.2.3 this was a switch.
fn switch_or_choice<'de, D: Deserializer<'de>>(from: D) -> Result<NoiseSuppression, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Saved {
        Switch(bool),
        Choice(NoiseSuppression),
    }
    Ok(match Saved::deserialize(from)? {
        Saved::Switch(false) => NoiseSuppression::Off,
        Saved::Switch(true) => NoiseSuppression::default(),
        Saved::Choice(choice) => choice,
    })
}

/// Saved on this computer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceSettings {
    pub mode: TalkMode,
    /// Push-to-talk key; see [`keys`].
    pub key: keys::Key,
    /// Voice activity opens the microphone above this loudness (dBFS).
    pub threshold_db: f32,
    pub echo_cancellation: bool,
    #[serde(deserialize_with = "switch_or_choice")]
    pub noise_suppression: NoiseSuppression,
    pub auto_gain: bool,
    /// Per-person volume; 1.0 unless listed.
    pub volumes: HashMap<UserId, f32>,
    /// How loud the watched stream's sound is, whoever's it is.
    pub stream_volume: f32,
    /// The app's own sounds: switches, people coming and going, streams.
    pub sounds: bool,
    /// The one for new messages.
    pub message_sound: bool,
    /// The text channel is shown next to a watched stream.
    pub chat_beside_stream: bool,
}

impl Default for VoiceSettings {
    fn default() -> Self {
        Self {
            mode: TalkMode::VoiceActivity,
            key: if cfg!(target_os = "macos") {
                "ROption".into()
            } else {
                "RControl".into()
            },
            threshold_db: -45.0,
            echo_cancellation: true,
            noise_suppression: NoiseSuppression::default(),
            auto_gain: true,
            volumes: HashMap::new(),
            stream_volume: 1.0,
            sounds: true,
            message_sound: true,
            chat_beside_stream: true,
        }
    }
}

/// What the engine tells the app.
#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    /// Send this to the server as a `voice_offer`.
    Offer {
        id: u32,
        sdp: String,
        tracks: Vec<VoiceTrack>,
        sending: Vec<OutgoingTrack>,
    },
    /// Sound flows (`true`) or got interrupted.
    Connected(bool),
    /// Your own microphone opened or closed.
    Speaking(bool),
    /// Round trip to the server.
    Ping { ms: u32 },
    /// Loudness of your microphone in dBFS, about 10 times a second.
    Level(f32),
    /// Something the user should know, e.g. no microphone.
    Problem(String),
    /// The screen is shared, but without the sound that was asked for; tell
    /// the others with a `voice_stream` and show why.
    ShareSilent(String),
    /// How the shared screen goes out, every other second.
    ShareSending(stream::Sending),
    /// How the screen of `user`, whom you watch, arrives, every other second.
    ScreenArriving {
        user: UserId,
        arriving: stream::Arriving,
    },
    /// Sharing stopped by itself (e.g. the shared window closed); tell the
    /// others with a `voice_stream` and show this.
    ShareEnded(String),
    /// This engine can't go on; leave or join again.
    Failed(String),
}

/// State the sound thread looks at for every frame.
struct Controls {
    muted: AtomicBool,
    deafened: AtomicBool,
    /// Push-to-talk key held, as reported by the app's own window.
    key_in_window: AtomicBool,
    /// The same, seen system-wide.
    key_anywhere: AtomicBool,
    settings: Mutex<Arc<VoiceSettings>>,
    stopped: AtomicBool,
}

impl Controls {
    fn settings(&self) -> Arc<VoiceSettings> {
        self.settings.lock().unwrap().clone()
    }

    fn silent(&self) -> bool {
        self.muted.load(Ordering::Relaxed) || self.deafened.load(Ordering::Relaxed)
    }

    fn key_held(&self) -> bool {
        self.key_in_window.load(Ordering::Relaxed) || self.key_anywhere.load(Ordering::Relaxed)
    }
}

/// One visit to a voice channel. Dropping it hangs up.
pub struct Engine {
    controls: Arc<Controls>,
    playback: Arc<Playback>,
    commands: mpsc::UnboundedSender<connection::Command>,
    pictures: stream::Pictures,
    mirror: stream::Mirror,
    _devices: Box<dyn Send>,
}

impl Engine {
    /// Open the sound devices and prepare the connection to `server_host`
    /// (name or IP address). Call [`Engine::set_people`] to get going.
    pub fn start(
        runtime: &tokio::runtime::Handle,
        server_host: &str,
        settings: VoiceSettings,
        muted: bool,
        deafened: bool,
        io: Box<dyn AudioIo>,
    ) -> anyhow::Result<(Engine, mpsc::UnboundedReceiver<Update>)> {
        let controls = Arc::new(Controls {
            muted: muted.into(),
            deafened: deafened.into(),
            key_in_window: false.into(),
            key_anywhere: false.into(),
            settings: Mutex::new(Arc::new(settings)),
            stopped: false.into(),
        });
        let (updates, update_rx) = mpsc::unbounded_channel();
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (blocks, block_rx) = std_mpsc::channel();
        let playback = Arc::new(Playback::new(blocks.clone()));
        playback.mixer.lock().unwrap().deafened = deafened;

        // WebRTC objects find the runtime through its context.
        let _context = runtime.enter();
        let (picture_tx, pictures) = tokio::sync::watch::channel(None);
        let mirror = stream::Mirror::default();
        let connection = connection::Connection::new(
            server_host,
            playback.clone(),
            controls.clone(),
            updates.clone(),
            picture_tx,
            mirror.clone(),
        )?;
        processing::spawn(block_rx, connection.microphone(), controls.clone(), updates)?;
        processing::spawn_key_watcher(controls.clone())?;
        let devices = io.start(blocks, playback.clone());
        runtime.spawn(connection.run(command_rx));
        let engine = Engine {
            controls,
            playback,
            commands,
            pictures,
            mirror,
            _devices: devices,
        };
        Ok((engine, update_rx))
    }

    /// Everyone else in the channel. Leads to an [`Update::Offer`] when needed.
    pub fn set_people(&self, people: Vec<UserId>) {
        let _ = self.commands.send(connection::Command::People(people));
    }

    /// For tests: make WebRTC believe the network takes only this much.
    #[doc(hidden)]
    pub fn pretend_network(&self, bits_per_second: u64) {
        let command = connection::Command::PretendNetwork(bits_per_second);
        let _ = self.commands.send(command);
    }

    /// Watch someone's shared screen (and hear its sound), or stop (`None`).
    pub fn watch(&self, user: Option<UserId>) {
        let _ = self.commands.send(connection::Command::Watch(user));
    }

    /// The newest picture of the watched screen.
    pub fn pictures(&self) -> stream::Pictures {
        self.pictures.clone()
    }

    /// What you share yourself, as your viewers would see it.
    pub fn mirror(&self) -> stream::Mirror {
        self.mirror.clone()
    }

    /// Share a screen, switch to another one, or stop (`None`). Problems
    /// starting it come back as [`Update::Problem`].
    pub fn share(&self, share: Option<stream::Share>) {
        let _ = self.commands.send(connection::Command::Share(share));
    }

    /// Whether anybody watches what you share. Nothing is captured, encoded
    /// or sent while nobody does.
    pub fn set_watched(&self, watched: bool) {
        let _ = self.commands.send(connection::Command::Watched(watched));
    }

    /// The server's answer to offer `id`.
    pub fn answer(&self, id: u32, sdp: String, port: u16) {
        let _ = self
            .commands
            .send(connection::Command::Answer { id, sdp, port });
    }

    pub fn set_muted(&self, muted: bool) {
        self.controls.muted.store(muted, Ordering::Relaxed);
    }

    pub fn set_deafened(&self, deafened: bool) {
        self.controls.deafened.store(deafened, Ordering::Relaxed);
        self.playback.mixer.lock().unwrap().deafened = deafened;
    }

    /// One of the app's own sounds, for you alone.
    pub fn play(&self, sound: sounds::Sound) {
        self.playback.mixer.lock().unwrap().play(sound.samples());
    }

    /// The app's own window saw the push-to-talk key go down or up.
    pub fn set_key_held(&self, held: bool) {
        self.controls.key_in_window.store(held, Ordering::Relaxed);
    }

    pub fn set_settings(&self, settings: VoiceSettings) {
        *self.controls.settings.lock().unwrap() = Arc::new(settings);
        let _ = self.commands.send(connection::Command::VolumesChanged);
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.controls.stopped.store(true, Ordering::Relaxed);
    }
}
