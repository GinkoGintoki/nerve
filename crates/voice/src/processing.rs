//! The sound thread: turns whatever the microphone delivers into clean 10 ms
//! frames, decides whether they're sent, and hands them to WebRTC.

use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use futures_util::FutureExt;
use libwebrtc::audio_frame::AudioFrame;
use libwebrtc::audio_source::native::NativeAudioSource;
use libwebrtc::native::apm::AudioProcessingModule;
use libwebrtc::native::audio_resampler::AudioResampler;
use tokio::sync::mpsc::UnboundedSender;

use crate::devices::Block;
use crate::gate::{self, Gate, TalkMode};
use crate::keys::KeyReader;
use crate::{Controls, FRAME, RATE, Update, VoiceSettings};

/// Report a microphone that delivers nothing but exact zeros for this long:
/// that's what macOS gives an app without the microphone permission.
const DEAD_MIC_FRAMES: u32 = 400;
/// Frames between two [`Update::Level`]s.
const LEVEL_EVERY: u32 = 10;

pub fn spawn(
    blocks: mpsc::Receiver<Block>,
    microphone: NativeAudioSource,
    controls: Arc<Controls>,
    updates: UnboundedSender<Update>,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("nerve-mic".into())
        .spawn(move || {
            let mut thread = Processor::new(microphone, controls, updates);
            // Ends when the devices and the playback side are gone.
            while let Ok(block) = blocks.recv() {
                match block {
                    Block::Mic {
                        samples,
                        channels,
                        rate,
                    } => thread.recorded(&samples, channels, rate),
                    Block::Played(mut frame) => {
                        if thread.settings.echo_cancellation {
                            let _ = thread
                                .apm
                                .process_reverse_stream(&mut frame, RATE as i32, 1);
                        }
                    }
                    Block::Problem(text) => {
                        let _ = thread.updates.send(Update::Problem(text));
                    }
                }
            }
        })
        .map(drop)
}

struct Processor {
    microphone: NativeAudioSource,
    controls: Arc<Controls>,
    updates: UnboundedSender<Update>,
    settings: Arc<VoiceSettings>,
    apm: AudioProcessingModule,
    resampler: AudioResampler,
    /// Recorded sound not yet filling a whole 10 ms frame, in device format.
    raw: Vec<i16>,
    raw_format: (u32, u32),
    gate: Gate,
    open: bool,
    frames: u32,
    peak_db: f32,
    silent_frames: u32,
}

fn new_apm(s: &VoiceSettings) -> AudioProcessingModule {
    // Echo, gain, high-pass (removes rumble), noise.
    AudioProcessingModule::new(
        s.echo_cancellation,
        s.auto_gain,
        s.echo_cancellation || s.noise_suppression,
        s.noise_suppression,
    )
}

impl Processor {
    fn new(
        microphone: NativeAudioSource,
        controls: Arc<Controls>,
        updates: UnboundedSender<Update>,
    ) -> Self {
        let settings = controls.settings();
        Self {
            microphone,
            controls,
            updates,
            apm: new_apm(&settings),
            settings,
            resampler: AudioResampler::default(),
            raw: Vec::new(),
            raw_format: (0, 0),
            gate: Gate::default(),
            open: false,
            frames: 0,
            peak_db: -100.0,
            silent_frames: 0,
        }
    }

    fn recorded(&mut self, samples: &[i16], channels: u32, rate: u32) {
        if self.raw_format != (channels, rate) {
            self.raw.clear(); // another microphone
            self.raw_format = (channels, rate);
        }
        self.raw.extend_from_slice(samples);
        let per_channel = rate / 100;
        let need = (per_channel * channels) as usize;
        if need == 0 {
            return;
        }
        while self.raw.len() >= need {
            let mono = self.resampler.remix_and_resample(
                &self.raw[..need],
                per_channel,
                channels,
                rate,
                1,
                RATE,
            );
            let mut frame = [0i16; FRAME];
            let len = mono.len().min(FRAME);
            frame[..len].copy_from_slice(&mono[..len]);
            self.raw.drain(..need);
            self.frame(frame);
        }
    }

    fn frame(&mut self, mut frame: [i16; FRAME]) {
        self.check_alive(&frame);
        let settings = self.controls.settings();
        if !Arc::ptr_eq(&settings, &self.settings) {
            let filters =
                |s: &VoiceSettings| (s.echo_cancellation, s.noise_suppression, s.auto_gain);
            if filters(&settings) != filters(&self.settings) {
                self.apm = new_apm(&settings);
            }
            self.settings = settings;
        }
        if let Err(err) = self.apm.process_stream(&mut frame, RATE as i32, 1) {
            log::debug!("sound clean-up: {err:?}");
        }

        let level = gate::level_db(&frame);
        self.peak_db = self.peak_db.max(level);
        self.frames += 1;
        if self.frames.is_multiple_of(LEVEL_EVERY) {
            let _ = self.updates.send(Update::Level(self.peak_db));
            self.peak_db = -100.0;
        }

        let open = self.gate.push(
            self.settings.mode,
            level >= self.settings.threshold_db,
            self.controls.key_held(),
            self.controls.silent(),
        );
        gate::apply(&mut frame, self.open, open);
        if open != self.open {
            self.open = open;
            let _ = self.updates.send(Update::Speaking(open));
        }

        // Silence is handed over too: WebRTC's clock counts these frames, and
        // Opus (DTX) sends next to nothing for them.
        let frame = AudioFrame {
            data: (&frame[..]).into(),
            sample_rate: RATE,
            num_channels: 1,
            samples_per_channel: FRAME as u32,
        };
        // Without a queue this finishes immediately.
        if let Some(Err(err)) = self.microphone.capture_frame(&frame).now_or_never() {
            log::debug!("microphone frame: {err:?}");
        }
    }

    fn check_alive(&mut self, frame: &[i16]) {
        if frame.iter().any(|s| *s != 0) {
            self.silent_frames = 0;
            return;
        }
        self.silent_frames = self.silent_frames.saturating_add(1);
        if self.silent_frames == DEAD_MIC_FRAMES {
            let hint = if cfg!(target_os = "macos") {
                " Allow it in System Settings → Privacy & Security → Microphone, then rejoin."
            } else {
                " Check that it isn't switched off."
            };
            let text = format!("Your microphone sends only silence.{hint}");
            let _ = self.updates.send(Update::Problem(text));
        }
    }
}

/// Watches the push-to-talk key system-wide while push-to-talk is on. With an
/// empty key name the keyboard isn't touched at all.
pub fn spawn_key_watcher(controls: Arc<Controls>) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("nerve-keys".into())
        .spawn(move || {
            let mut reader = None;
            while !controls.stopped.load(Ordering::Relaxed) {
                let settings = controls.settings();
                if settings.mode == TalkMode::PushToTalk && !settings.key.is_empty() {
                    let held = reader.get_or_insert_with(KeyReader::new).held();
                    let held = held.contains(&settings.key);
                    controls.key_anywhere.store(held, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(10));
                } else {
                    controls.key_anywhere.store(false, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        })
        .map(drop)
}
