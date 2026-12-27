//! The sound thread: turns whatever the microphone delivers into clean 10 ms
//! frames, decides whether they're sent, and hands them to WebRTC.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, mpsc};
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
/// How long after joining to look for what the last call has learned: whoever
/// changes channels starts the new call a moment before the old one ends.
const LOOK_FOR: u32 = 100;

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
                            let apm = &mut thread.cleaner.apm;
                            let _ = apm.process_reverse_stream(&mut frame, RATE as i32, 1);
                        }
                    }
                    Block::Problem(text) => {
                        let _ = thread.updates.send(Update::Problem(text));
                    }
                }
            }
            thread.cleaner.keep();
        })
        .map(drop)
}

/// Which of the clean-up's filters are on: echo, noise, gain.
type Filters = (bool, bool, bool);

fn filters(s: &VoiceSettings) -> Filters {
    (s.echo_cancellation, s.noise_suppression, s.auto_gain)
}

/// Removes echo and noise, and evens out loudness.
///
/// All of that has to be learned: until the others have talked for about five
/// seconds, echo cancellation takes a third to a half of what you say over
/// them for an echo and cuts it out, even with headphones. So what one call
/// has learned is kept for the next.
struct Cleaner {
    apm: AudioProcessingModule,
    filters: Filters,
}

/// What the last call has learned.
static LEARNED: Mutex<Option<Cleaner>> = Mutex::new(None);

impl Cleaner {
    fn new(filters: Filters) -> Self {
        let (echo, noise, gain) = filters;
        // Echo, gain, high-pass (removes rumble), noise.
        let apm = AudioProcessingModule::new(echo, gain, echo || noise, noise);
        Self { apm, filters }
    }

    /// The one that the last call left, if it did the same.
    fn learned(filters: Filters) -> Option<Self> {
        let mut learned = LEARNED.lock().unwrap();
        learned.take_if(|cleaner| cleaner.filters == filters)
    }

    /// Leave this one to the next call.
    fn keep(self) {
        *LEARNED.lock().unwrap() = Some(self);
    }

    fn clean(&mut self, frame: &mut [i16]) {
        if let Err(err) = self.apm.process_stream(frame, RATE as i32, 1) {
            log::debug!("sound clean-up: {err:?}");
        }
    }
}

struct Processor {
    microphone: NativeAudioSource,
    controls: Arc<Controls>,
    updates: UnboundedSender<Update>,
    settings: Arc<VoiceSettings>,
    cleaner: Cleaner,
    /// Frames for which to go on looking for what the last call has learned.
    look_for: u32,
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
            cleaner: Cleaner::new(filters(&settings)),
            look_for: LOOK_FOR,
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
            if filters(&settings) != self.cleaner.filters {
                self.cleaner = Cleaner::new(filters(&settings));
            }
            self.settings = settings;
        }
        if self.look_for > 0 {
            self.look_for -= 1;
            if let Some(cleaner) = Cleaner::learned(self.cleaner.filters) {
                log::info!("sound clean-up: goes on where the last call ended");
                self.cleaner = cleaner;
                self.look_for = 0;
            }
        }
        self.cleaner.clean(&mut frame);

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

#[cfg(test)]
mod tests {
    use super::*;

    /// Something like a person talking: a pitch that wanders, overtones, and
    /// syllables with pauses in between.
    struct Voice {
        pitch: f32,
        syllables: f32,
        phase: f32,
        at: usize,
    }

    impl Voice {
        fn new(pitch: f32, syllables: f32) -> Self {
            let (phase, at) = (0.0, 0);
            Self {
                pitch,
                syllables,
                phase,
                at,
            }
        }

        fn talk(&mut self, loudness: f32) -> [i16; FRAME] {
            std::array::from_fn(|_| {
                let t = self.at as f32 / RATE as f32;
                self.at += 1;
                let wander = 1.0 + 0.2 * (t * 1.7).sin() + 0.1 * (t * 5.3).sin();
                self.phase += std::f32::consts::TAU * self.pitch * wander / RATE as f32;
                let tones: f32 = (1..20)
                    .map(|n| (self.phase * n as f32).sin() / n as f32)
                    .sum();
                let syllable = (t * self.syllables * std::f32::consts::TAU).sin().max(0.0);
                let sentence = if t % 3.1 < 2.4 { 1.0 } else { 0.0 };
                (tones * syllable * sentence * loudness) as i16
            })
        }
    }

    /// Two people talk at once, with headphones: nothing of the other one gets
    /// into this microphone. Returns how much of what this one says is cut.
    fn cut(cleaner: &mut Cleaner, seconds: u32) -> f32 {
        let (mut me, mut other) = (Voice::new(210.0, 3.1), Voice::new(120.0, 2.3));
        let (mut said, mut cut) = (0, 0);
        for _ in 0..seconds * 100 {
            let mut played = other.talk(9_000.0);
            let mut frame = me.talk(6_000.0);
            let before = gate::level_db(&frame);
            let apm = &mut cleaner.apm;
            apm.process_reverse_stream(&mut played, RATE as i32, 1)
                .unwrap();
            cleaner.clean(&mut frame);
            if before > -35.0 {
                said += 1;
                cut += (gate::level_db(&frame) < before - 12.0) as u32;
            }
        }
        cut as f32 / said as f32
    }

    #[test]
    fn whoever_comes_back_is_heard_at_once() {
        let all = (true, true, true);
        let mut first = Cleaner::new(all);
        let joined = cut(&mut first, 4);
        cut(&mut first, 20);
        first.keep();

        assert!(Cleaner::learned((true, true, false)).is_none(), "another");
        let mut second = Cleaner::learned(all).expect("the last call's");
        let back = cut(&mut second, 4);
        println!("cut after joining: {joined:.2}, after coming back: {back:.2}");
        assert!(back < 0.3 && back < joined / 2.0, "{joined} {back}");
        assert!(Cleaner::learned(all).is_none(), "one call at a time");
    }
}
