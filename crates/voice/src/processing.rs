//! The sound thread: turns whatever the microphone delivers into clean 10 ms
//! frames, decides whether they're sent, and hands them to WebRTC.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use libwebrtc::audio_frame::AudioFrame;
use libwebrtc::audio_source::native::NativeAudioSource;
use libwebrtc::native::apm::AudioProcessingModule;
use libwebrtc::native::audio_resampler::AudioResampler;
use nerve_denoise::{Denoiser, Model};
use tokio::sync::mpsc::UnboundedSender;

use crate::devices::Block;
use crate::gate::{self, Gate, TalkMode};
use crate::keys::KeyReader;
use crate::{Controls, FRAME, NoiseSuppression, RATE, Update, VoiceSettings};

/// Report a microphone that delivers nothing but exact zeros for this long:
/// that's what macOS gives an app without the microphone permission.
const DEAD_MIC_FRAMES: u32 = 400;
/// Frames between two [`Update::Level`]s.
const LEVEL_EVERY: u32 = 10;
/// How long after joining to look for what the last call has learned: whoever
/// changes channels starts the new call a moment before the old one ends.
const LOOK_FOR: u32 = 100;
/// How often to look whether the strong noise suppression keeps up, in frames.
const CHECK_EVERY: u32 = 200;
/// The part of the time that it may take. It needs a tenth, but not every
/// computer is quick, and a game may leave it nothing.
const MOST_OF_THE_TIME: f32 = 0.5;

pub fn spawn(
    blocks: mpsc::Receiver<Block>,
    microphone: NativeAudioSource,
    controls: Arc<Controls>,
    updates: UnboundedSender<Update>,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("nerve-mic".into())
        .spawn(move || {
            // With every core busy, strong noise suppression would otherwise
            // fall behind by seconds; like this it takes 5 ms at most.
            nerve_capture::screen::hurry();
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

/// Which of the clean-up's filters are on.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Filters {
    echo: bool,
    noise: NoiseSuppression,
    gain: bool,
}

/// Removes echo and noise, and evens out loudness.
///
/// All of that has to be learned: until the others have talked for about five
/// seconds, echo cancellation takes a third to a half of what you say over
/// them for an echo and cuts it out, even with headphones. So what one call
/// has learned is kept for the next.
struct Cleaner {
    apm: AudioProcessingModule,
    /// With strong noise suppression the gain comes after it, on its own:
    /// while nobody talks it makes whatever is left louder, and before the
    /// network that would be the keyboard.
    gain: Option<AudioProcessingModule>,
    filters: Filters,
}

/// What the last call has learned.
static LEARNED: Mutex<Option<Cleaner>> = Mutex::new(None);

impl Cleaner {
    fn new(filters: Filters) -> Self {
        let Filters { echo, noise, gain } = filters;
        let strong = noise == NoiseSuppression::Strong;
        let rumble = echo || noise != NoiseSuppression::Off;
        let standard = noise == NoiseSuppression::Standard;
        // Echo, gain, high-pass (removes rumble), noise.
        let apm = AudioProcessingModule::new(echo, gain && !strong, rumble, standard);
        let gain = (gain && strong).then(|| AudioProcessingModule::new(false, true, false, false));
        Self { apm, gain, filters }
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
        run(&mut self.apm, frame);
    }

    /// The gain, when it has to wait for the strong noise suppression.
    fn even_out(&mut self, frame: &mut [i16]) {
        if let Some(gain) = &mut self.gain {
            run(gain, frame);
        }
    }
}

fn run(apm: &mut AudioProcessingModule, frame: &mut [i16]) {
    if let Err(err) = apm.process_stream(frame, RATE as i32, 1) {
        log::debug!("sound clean-up: {err:?}");
    }
}

/// The strong noise suppression, and whether this computer has time for it.
struct Strong {
    denoiser: Denoiser,
    frames: u32,
    took: Duration,
    /// Everything since the start of the call, for the log.
    total: (u64, Duration),
    /// Frames with a voice in them, and the microphone's loudest one in dB.
    /// If somebody isn't heard, this tells the network from the microphone.
    voice: u64,
    loudest: f32,
}

impl Strong {
    /// Gets the network ready on a thread of its own: that takes a third of
    /// a second, and the microphone can't wait.
    fn load() -> mpsc::Receiver<Arc<Model>> {
        let (done, loading) = mpsc::channel();
        let load = move || match Model::load() {
            Ok(model) => drop(done.send(model)),
            Err(err) => log::error!("strong noise suppression: {err:#}"),
        };
        let thread = std::thread::Builder::new().name("nerve-denoise".into());
        if let Err(err) = thread.spawn(load) {
            log::error!("strong noise suppression: {err}");
        }
        loading
    }

    fn new(model: &Arc<Model>) -> anyhow::Result<Self> {
        Ok(Self {
            denoiser: Denoiser::new(model)?,
            frames: 0,
            took: Duration::ZERO,
            total: (0, Duration::ZERO),
            voice: 0,
            loudest: -100.0,
        })
    }

    /// Leaves only the voice, or says why that's no use here.
    fn clean(&mut self, frame: &mut [i16; FRAME]) -> anyhow::Result<()> {
        self.loudest = self.loudest.max(gate::level_db(frame));
        let start = Instant::now();
        let mut samples = frame.map(|s| s as f32 / 32_768.0);
        self.denoiser.process(&mut samples)?;
        self.voice += self.denoiser.hears_a_voice() as u64;
        *frame = samples.map(|s| (s * 32_768.0).round() as i16);
        self.keeps_up(start.elapsed())
    }

    fn keeps_up(&mut self, took: Duration) -> anyhow::Result<()> {
        self.frames += 1;
        self.took += took;
        if self.frames < CHECK_EVERY {
            return Ok(());
        }
        let sound = Duration::from_millis(10) * self.frames;
        let part = self.took.div_duration_f32(sound);
        self.total.0 += self.frames as u64;
        self.total.1 += self.took;
        (self.frames, self.took) = (0, Duration::ZERO);
        anyhow::ensure!(
            part < MOST_OF_THE_TIME,
            "this computer is too busy for it ({:.0} % of the time)",
            part * 100.0
        );
        Ok(())
    }
}

impl Drop for Strong {
    fn drop(&mut self) {
        let (frames, took) = self.total;
        if frames > 0 {
            let average = took.as_secs_f64() * 1e3 / frames as f64;
            let voice = self.voice as f64 * 100.0 / frames as f64;
            log::info!(
                "strong noise suppression: {average:.2} ms for each 10 ms of sound, a voice in \
                 {voice:.0} % of it, the microphone at most {:.0} dB",
                self.loudest
            );
        }
    }
}

/// The filters for these settings: until the strong noise suppression is
/// there, the standard one stands in.
fn filters(settings: &VoiceSettings, strong: bool) -> Filters {
    let noise = match settings.noise_suppression {
        NoiseSuppression::Strong if !strong => NoiseSuppression::Standard,
        noise => noise,
    };
    Filters {
        echo: settings.echo_cancellation,
        noise,
        gain: settings.auto_gain,
    }
}

struct Processor {
    microphone: NativeAudioSource,
    controls: Arc<Controls>,
    updates: UnboundedSender<Update>,
    settings: Arc<VoiceSettings>,
    cleaner: Cleaner,
    /// Strong noise suppression, once it's loaded.
    strong: Option<Strong>,
    loading: Option<mpsc::Receiver<Arc<Model>>>,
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
        let strong = settings.noise_suppression == NoiseSuppression::Strong;
        Self {
            microphone,
            controls,
            updates,
            cleaner: Cleaner::new(filters(&settings, false)),
            strong: None,
            loading: strong.then(Strong::load),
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
        self.follow_settings();
        if self.look_for > 0 {
            self.look_for -= 1;
            if let Some(cleaner) = Cleaner::learned(self.cleaner.filters) {
                log::info!("sound clean-up: goes on where the last call ended");
                self.cleaner = cleaner;
                self.look_for = 0;
            }
        }
        let muted = self.controls.silent();
        let level = self.clean(&mut frame, muted);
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
            muted,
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

    /// Takes echo and noise out of a frame. Returns how loud it is then.
    fn clean(&mut self, frame: &mut [i16; FRAME], muted: bool) -> f32 {
        self.cleaner.clean(frame);
        let Some(strong) = &mut self.strong else {
            return gate::level_db(frame);
        };
        if muted {
            // Nobody hears this, so the network can sleep: given silence, it
            // does. The meter shows the sound as it is before.
            let level = gate::level_db(frame);
            frame.fill(0);
            let _ = strong.denoiser.process(&mut [0.0; FRAME]);
            return level;
        }
        if let Err(err) = strong.clean(frame) {
            self.give_up(&err);
        }
        self.cleaner.even_out(frame);
        gate::level_db(frame)
    }

    /// Changes in the audio settings, and the network once it's loaded.
    fn follow_settings(&mut self) {
        let settings = self.controls.settings();
        if !Arc::ptr_eq(&settings, &self.settings) {
            if settings.noise_suppression != self.settings.noise_suppression {
                let strong = settings.noise_suppression == NoiseSuppression::Strong;
                self.strong = None;
                self.loading = strong.then(Strong::load);
            }
            self.settings = settings;
        }
        if let Some(model) = self.loading.as_ref().and_then(|l| l.try_recv().ok()) {
            self.loading = None;
            match Strong::new(&model) {
                Ok(strong) => self.strong = Some(strong),
                Err(err) => log::error!("strong noise suppression: {err:#}"),
            }
        }
        let filters = filters(&self.settings, self.strong.is_some());
        if filters != self.cleaner.filters {
            self.cleaner = Cleaner::new(filters);
            self.look_for = LOOK_FOR;
        }
    }

    /// The strong noise suppression is no use here: go on with the standard
    /// one until the next call.
    fn give_up(&mut self, why: &anyhow::Error) {
        log::warn!("strong noise suppression: {why:#}");
        self.strong = None;
        let text = format!("Strong noise suppression is off for this call: {why:#}.");
        let _ = self.updates.send(Update::Problem(text));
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
    use tokio::sync::mpsc::UnboundedReceiver;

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
        let all = Filters {
            echo: true,
            noise: NoiseSuppression::Strong,
            gain: true,
        };
        let another = Filters { gain: false, ..all };
        let mut first = Cleaner::new(all);
        let joined = cut(&mut first, 4);
        cut(&mut first, 20);
        first.keep();

        assert!(Cleaner::learned(another).is_none(), "another");
        let mut second = Cleaner::learned(all).expect("the last call's");
        let back = cut(&mut second, 4);
        println!("cut after joining: {joined:.2}, after coming back: {back:.2}");
        assert!(back < 0.3 && back < joined / 2.0, "{joined} {back}");
        assert!(Cleaner::learned(all).is_none(), "one call at a time");
    }

    fn processor(noise: NoiseSuppression) -> (Processor, UnboundedReceiver<Update>) {
        let settings = VoiceSettings {
            noise_suppression: noise,
            ..Default::default()
        };
        let controls = Arc::new(Controls {
            muted: false.into(),
            deafened: false.into(),
            key_in_window: false.into(),
            key_anywhere: false.into(),
            settings: Mutex::new(Arc::new(settings)),
            stopped: false.into(),
        });
        let microphone = NativeAudioSource::new(Default::default(), RATE, 1, 0);
        let (updates, received) = tokio::sync::mpsc::unbounded_channel();
        let mut processor = Processor::new(microphone, controls, updates);
        // The network gets ready while nobody talks yet.
        let start = Instant::now();
        while processor.loading.is_some() {
            assert!(start.elapsed() < Duration::from_secs(30), "still loading");
            assert_eq!(processor.cleaner.filters.noise, NoiseSuppression::Standard);
            std::thread::sleep(Duration::from_millis(10));
            processor.follow_settings();
        }
        assert_eq!(processor.cleaner.filters.noise, noise);
        (processor, received)
    }

    /// Somebody types: nine keys a second, each a short crack when it goes
    /// down and a quieter one when it comes up, none like the last.
    struct Keyboard {
        random: u32,
        at: usize,
        next: usize,
        loudness: f32,
        ring: [f32; 2],
        tone: f32,
    }

    impl Keyboard {
        fn new() -> Self {
            Self {
                random: 1,
                at: 0,
                next: 0,
                loudness: 0.0,
                ring: [0.0; 2],
                tone: 1.0,
            }
        }

        /// Between -1 and 1.
        fn random(&mut self) -> f32 {
            self.random ^= self.random << 13;
            self.random ^= self.random >> 17;
            self.random ^= self.random << 5;
            self.random as f32 / u32::MAX as f32 * 2.0 - 1.0
        }

        fn types(&mut self, loudness: f32) -> [i16; FRAME] {
            std::array::from_fn(|_| {
                if self.at == self.next {
                    let down = self.loudness < 0.7;
                    self.loudness = if down { 1.0 } else { 0.5 };
                    let wait = if down { 0.07 } else { 0.041 };
                    let wait = wait * (1.0 + 0.4 * self.random());
                    self.next += (wait * RATE as f32) as usize;
                    self.tone = 1.0 + 0.4 * self.random();
                    let hit = self.random();
                    self.ring[0] += self.loudness * (3.0 + hit);
                }
                self.at += 1;
                // Plastic rings around 2.5 kHz for a few milliseconds.
                let turn = std::f32::consts::TAU * 2_500.0 * self.tone / RATE as f32;
                let [last, before] = self.ring;
                let now = 0.985 * (2.0 * turn.cos() * last - 0.985 * before);
                self.ring = [now, last];
                let hiss = self.random() * now.abs();
                ((now + hiss) * loudness) as i16
            })
        }
    }

    /// Somebody says a sentence over and over, with a second in between. The
    /// network knows a person from something that only resembles one.
    fn person() -> impl FnMut() -> [i16; FRAME] {
        let speech = include_bytes!("../../denoise/testdata/speech.raw");
        let speech = speech
            .chunks_exact(2)
            .flat_map(|b| [i16::from_le_bytes([b[0], b[1]]); 2]);
        let mut sound: Vec<i16> = speech.collect();
        sound.resize(5 * RATE as usize, 0);
        let mut sound = sound.into_iter().cycle();
        move || std::array::from_fn(|_| sound.next().unwrap())
    }

    /// What comes out for ten seconds of a sound, after three to get used to
    /// it: how loud each frame is, in dB.
    fn heard(noise: NoiseSuppression, mut sound: impl FnMut() -> [i16; FRAME]) -> Vec<f32> {
        let (mut processor, _updates) = processor(noise);
        let mut level = |_| processor.clean(&mut sound(), false);
        (0..1300).map(&mut level).skip(300).collect()
    }

    /// How loud the loud moments are.
    fn loud(levels: &[f32]) -> f32 {
        let mut levels = levels.to_vec();
        levels.sort_by(f32::total_cmp);
        levels[levels.len() * 95 / 100]
    }

    #[test]
    fn strong_noise_suppression_takes_out_the_keyboard_but_not_the_voice() {
        use NoiseSuppression::{Off, Standard, Strong};
        let threshold = VoiceSettings::default().threshold_db;
        let opens = |levels: &[f32]| {
            let open = levels.iter().filter(|db| **db >= threshold).count();
            open as f32 / levels.len() as f32
        };
        let keys = [Off, Standard, Strong].map(|noise| {
            let mut keyboard = Keyboard::new();
            let levels = heard(noise, || keyboard.types(500.0));
            let keys = (loud(&levels), opens(&levels));
            println!("{noise:?}: keys {:.0} dB, open {:.2}", keys.0, keys.1);
            keys
        });
        assert!(keys[1].0 > -45.0, "the test's keyboard is hard: {keys:?}");
        assert!(keys[2].0 < keys[1].0 - 25.0 && keys[2].1 < 0.01, "{keys:?}");

        // Somebody talks, and types at the same time.
        let voice = [Off, Strong].map(|noise| heard(noise, person()));
        let (mut me, mut keyboard) = (person(), Keyboard::new());
        let both = heard(Strong, || {
            let (voice, keys) = (me(), keyboard.types(500.0));
            std::array::from_fn(|i| voice[i].saturating_add(keys[i]))
        });
        // Strong comes three frames later. Where the voice is loud, it stays
        // so; when it pauses, nothing is left.
        let (mut kept, mut pause) = ([0, 0, 0], Vec::new());
        for (i, &plain) in voice[0].iter().enumerate().take(990) {
            if plain > -30.0 {
                kept[0] += 1;
                kept[1] += (voice[1][i + 3] > plain - 6.0) as u32;
                kept[2] += (both[i + 3] > plain - 6.0) as u32;
            } else if (430..500).contains(&((i + 300) % 500)) {
                pause.push(both[i]);
            }
        }
        println!("voice kept {kept:?}, in pauses {:.0} dB", loud(&pause));
        assert!(kept[0] > 300 && kept[1] * 100 > kept[0] * 97, "{kept:?}");
        assert!(kept[2] * 100 > kept[0] * 90, "{kept:?}");
        assert!(loud(&pause) < threshold - 10.0, "{pause:?}");
    }

    /// Turned down in Windows, or far away: the other filters make up for
    /// that, and so must this one.
    #[test]
    fn a_quiet_microphone_is_loud_enough_in_every_mode() {
        use NoiseSuppression::{Off, Standard, Strong};
        let threshold = VoiceSettings::default().threshold_db;
        for noise in [Off, Standard, Strong] {
            let (mut me, mut hiss) = (person(), Keyboard::new());
            let quiet = || me().map(|s| (s as f32 / 40.0 + hiss.random() * 3.0).round() as i16);
            let levels = heard(noise, quiet);
            let open = levels.iter().filter(|db| **db >= threshold).count();
            println!(
                "{noise:?}: open {open} of 1000 frames, {:.0} dB",
                loud(&levels)
            );
            assert!(open > 300 && loud(&levels) > -35.0, "{noise:?}: {open}");
        }
    }

    #[test]
    fn the_network_sleeps_while_nobody_can_hear_you() {
        let (mut processor, _updates) = processor(NoiseSuppression::Strong);
        let mut me = person();
        for _ in 0..500 {
            processor.clean(&mut me(), false);
        }
        let mut loudest: f32 = -100.0;
        for _ in 0..500 {
            let mut frame = me();
            loudest = loudest.max(processor.clean(&mut frame, true));
            assert_eq!(frame, [0; FRAME]);
        }
        assert!(loudest > -30.0, "the meter goes on: {loudest}");
        let start = Instant::now();
        for _ in 0..1000 {
            processor.clean(&mut [100; FRAME], true);
        }
        let took = start.elapsed();
        println!("ten seconds of sound while muted: {took:?}");
        let mut loudest: f32 = -100.0;
        for _ in 0..500 {
            loudest = loudest.max(processor.clean(&mut me(), false));
        }
        assert!(loudest > -30.0, "heard again: {loudest}");
    }

    #[test]
    fn a_computer_without_time_gets_the_standard_noise_suppression() {
        let (mut processor, mut updates) = processor(NoiseSuppression::Strong);
        let strong = processor.strong.as_mut().unwrap();
        for _ in 1..CHECK_EVERY {
            strong.keeps_up(Duration::from_millis(7)).unwrap();
        }
        processor.clean(&mut person()(), false);
        let update = updates.try_recv().unwrap();
        println!("{update:?}");
        assert!(matches!(update, Update::Problem(_)));
        processor.follow_settings();
        assert_eq!(processor.cleaner.filters.noise, NoiseSuppression::Standard);

        // Other settings don't bring it back, choosing it does.
        for (noise, loads) in [
            (NoiseSuppression::Strong, false),
            (NoiseSuppression::Off, false),
            (NoiseSuppression::Strong, true),
        ] {
            let settings = VoiceSettings {
                noise_suppression: noise,
                ..Default::default()
            };
            *processor.controls.settings.lock().unwrap() = Arc::new(settings);
            processor.follow_settings();
            assert_eq!(processor.loading.is_some(), loads, "{noise:?}");
        }
    }
}
