//! Nerve media test app.
//!
//! Question it answers: can a native GPUI app with libwebrtc capture a screen,
//! encode it at 1080p60, send it over a real WebRTC connection, decode it and
//! paint it smoothly, and at what CPU, memory and delay cost?
//!
//! This first version loops back inside one process (sender and receiver are
//! two PeerConnections talking over localhost UDP), so it measures the whole
//! client pipeline without network effects.
//!
//! ```sh
//! cargo run --release -p media-spike -- --source pattern --seconds 20
//! cargo run --release -p media-spike -- --source screen
//! cargo run --release -p media-spike -- --source screen --play   # hear the received sound
//! ```

mod audio;
mod media;
mod stats;
mod ui;

use clap::{Parser, ValueEnum};
use libwebrtc::prelude::DegradationPreference;
use libwebrtc::rtp_sender::VideoEncoderBackend;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Source {
    /// The main display (needs Screen Recording permission on macOS).
    Screen,
    /// A synthetic, hard-to-encode 1080p test pattern.
    Pattern,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Codec {
    H264,
    H265,
    Vp8,
    Vp9,
    Av1,
}

impl Codec {
    pub fn mime(self) -> &'static str {
        match self {
            Codec::H264 => "H264",
            Codec::H265 => "H265",
            Codec::Vp8 => "VP8",
            Codec::Vp9 => "VP9",
            Codec::Av1 => "AV1",
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Encoder {
    Auto,
    Hardware,
    Software,
}

impl Encoder {
    pub fn backend(self) -> VideoEncoderBackend {
        match self {
            Encoder::Auto => VideoEncoderBackend::Auto,
            Encoder::Hardware => VideoEncoderBackend::Hardware,
            Encoder::Software => VideoEncoderBackend::Software,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Degradation {
    /// Keep 60 fps, lower resolution under pressure (games).
    Framerate,
    /// Keep resolution, drop fps under pressure (text, code).
    Resolution,
    Balanced,
}

impl Degradation {
    pub fn preference(self) -> DegradationPreference {
        match self {
            Degradation::Framerate => DegradationPreference::MaintainFramerate,
            Degradation::Resolution => DegradationPreference::MaintainResolution,
            Degradation::Balanced => DegradationPreference::Balanced,
        }
    }
}

#[derive(Debug, Clone, Parser)]
#[command(about = "Nerve media test: screen → WebRTC → GPUI, with measurements")]
pub struct Args {
    #[arg(long, value_enum, default_value = "screen")]
    pub source: Source,
    #[arg(long, value_enum, default_value = "h264")]
    pub codec: Codec,
    #[arg(long, value_enum, default_value = "auto")]
    pub encoder: Encoder,
    #[arg(long, value_enum, default_value = "framerate")]
    pub degradation: Degradation,
    /// Maximum video bitrate.
    #[arg(long, default_value_t = 8.0)]
    pub bitrate_mbps: f64,
    /// Bandwidth estimator floor.
    #[arg(long, default_value_t = 4.0)]
    pub min_bitrate_mbps: f64,
    #[arg(long, default_value_t = 60)]
    pub fps: u32,
    /// Let WebRTC smooth playout (adds delay); default delivers frames immediately.
    #[arg(long)]
    pub smooth_playout: bool,
    /// Quit after this many seconds and print a summary.
    #[arg(long)]
    pub seconds: Option<u64>,
    /// Use the macOS system picker to choose what to share.
    #[arg(long)]
    pub picker: bool,
    /// Sound sent along with the video.
    #[arg(long, value_enum, default_value = "auto")]
    pub audio: audio::AudioSource,
    /// Opus bitrate for the sound.
    #[arg(long, default_value_t = 128)]
    pub audio_kbps: u32,
    /// Play the received sound through the speakers.
    #[arg(long)]
    pub play: bool,
}

impl Args {
    pub fn audio_source(&self) -> audio::AudioSource {
        match (self.audio, self.source) {
            (audio::AudioSource::Auto, Source::Screen) => audio::AudioSource::System,
            (audio::AudioSource::Auto, Source::Pattern) => audio::AudioSource::Tone,
            (other, _) => other,
        }
    }
}

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let args = Args::parse();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let outputs = media::start(args.clone(), &runtime)?;
    ui::run(outputs, args);
    drop(runtime);
    Ok(())
}
