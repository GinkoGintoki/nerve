//! Voice for the Nerve app: microphone → clean-up → gate → Opus → server, and
//! everyone else's sound → mixer → speakers.
//!
//! [`Engine`] is one visit to a voice channel. It knows nothing about the
//! gateway: it hands out [`Update::Offer`]s to send and is given the answers.

mod connection;
pub mod devices;
pub mod gate;
pub mod keys;
pub mod mixer;
mod processing;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc as std_mpsc};

use nerve_proto::{UserId, VoiceTrack};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use devices::{AudioIo, Playback};
use gate::TalkMode;

/// Everything inside runs at 48 kHz, in frames of 10 ms, as WebRTC does.
pub const RATE: u32 = 48_000;
pub const FRAME: usize = 480;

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
    pub noise_suppression: bool,
    pub auto_gain: bool,
    /// Per-person volume; 1.0 unless listed.
    pub volumes: HashMap<UserId, f32>,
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
            noise_suppression: true,
            auto_gain: true,
            volumes: HashMap::new(),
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
        let connection = connection::Connection::new(
            server_host,
            playback.clone(),
            controls.clone(),
            updates.clone(),
        )?;
        processing::spawn(block_rx, connection.microphone(), controls.clone(), updates)?;
        processing::spawn_key_watcher(controls.clone())?;
        let devices = io.start(blocks, playback.clone());
        runtime.spawn(connection.run(command_rx));
        let engine = Engine {
            controls,
            playback,
            commands,
            _devices: devices,
        };
        Ok((engine, update_rx))
    }

    /// Everyone else in the channel. Leads to an [`Update::Offer`] when needed.
    pub fn set_people(&self, people: Vec<UserId>) {
        let _ = self.commands.send(connection::Command::People(people));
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
