//! The app's own short sounds: for switches, people who come and go, shared
//! screens and messages. They are computed, not recorded: a few notes each, as
//! on a small marimba. What starts goes up, what ends is the same backwards.

use std::f32::consts::TAU;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use cpal::traits::HostTrait;

use crate::RATE;
use crate::devices::{Playback, open_speakers};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sound {
    Muted,
    Unmuted,
    /// You hear nobody from now on.
    Deafened,
    Undeafened,
    /// You are in a voice channel now.
    Joined,
    Left,
    SomeoneJoined,
    SomeoneLeft,
    /// Someone in the channel shares their screen, maybe you.
    StreamStarted,
    StreamStopped,
    /// The push-to-talk key opened the microphone.
    TalkKeyDown,
    TalkKeyUp,
    Message,
}

/// How a sound's notes follow each other.
struct Tune {
    /// As MIDI numbers: 69 is A4 (440 Hz), 12 more are an octave.
    notes: &'static [u8],
    /// From one note to the next, in ms.
    step: f32,
    /// After this many ms, a note has only 37% of its loudness left.
    ring: f32,
    /// The loudest moment, 0 to 1. Voices reach about 0.5.
    peak: f32,
}

impl Sound {
    pub const ALL: [Self; 13] = [
        Self::Muted,
        Self::Unmuted,
        Self::Deafened,
        Self::Undeafened,
        Self::Joined,
        Self::Left,
        Self::SomeoneJoined,
        Self::SomeoneLeft,
        Self::StreamStarted,
        Self::StreamStopped,
        Self::TalkKeyDown,
        Self::TalkKeyUp,
        Self::Message,
    ];

    fn tune(self) -> Tune {
        let (notes, step, ring, peak): (&[u8], _, _, _) = match self {
            Self::Muted => (&[79, 72], 75., 45., 0.2),
            Self::Unmuted => (&[72, 79], 75., 45., 0.2),
            Self::Deafened => (&[74, 69, 62], 75., 55., 0.22),
            Self::Undeafened => (&[62, 69, 74], 75., 55., 0.22),
            Self::Joined => (&[65, 72, 77], 95., 110., 0.24),
            Self::Left => (&[77, 72, 65], 95., 110., 0.24),
            Self::SomeoneJoined => (&[69, 76], 120., 100., 0.18),
            Self::SomeoneLeft => (&[76, 69], 120., 100., 0.18),
            Self::StreamStarted => (&[72, 76, 79, 84], 65., 80., 0.2),
            Self::StreamStopped => (&[84, 79, 76, 72], 65., 80., 0.2),
            Self::TalkKeyDown => (&[84], 0., 14., 0.08),
            Self::TalkKeyUp => (&[77], 0., 14., 0.08),
            Self::Message => (&[83, 88], 70., 120., 0.2),
        };
        Tune {
            notes,
            step,
            ring,
            peak,
        }
    }

    /// Mono, at [`RATE`].
    pub fn samples(self) -> Vec<f32> {
        /// Notes start this softly, or they would click.
        const ATTACK: f32 = 0.003;
        /// Parts of a note: how many times its pitch, how loud, and how much
        /// longer than the ring it lasts. The fourth is what makes it wooden.
        const PARTS: [(f32, f32, f32); 3] = [(1., 1., 1.), (2., 0.12, 0.6), (3.95, 0.2, 0.25)];

        let tune = self.tune();
        let ring = tune.ring / 1000.;
        let last = tune.step / 1000. * (tune.notes.len() - 1) as f32;
        let length = last + ring * 4.;
        let mut out = vec![0.; (length * RATE as f32) as usize];
        for (n, note) in tune.notes.iter().enumerate() {
            let hz = 440. * 2f32.powf((*note as f32 - 69.) / 12.);
            let start = (tune.step / 1000. * n as f32 * RATE as f32) as usize;
            for (i, sample) in out[start..].iter_mut().enumerate() {
                let t = i as f32 / RATE as f32;
                let rise = (t / ATTACK).min(1.);
                let tone: f32 = PARTS
                    .iter()
                    .map(|(pitch, loud, lasts)| {
                        loud * (-t / (ring * lasts)).exp() * (TAU * hz * pitch * t).sin()
                    })
                    .sum();
                *sample += rise * tone;
            }
        }
        let loudest = out.iter().fold(0f32, |most, s| most.max(s.abs()));
        let end = out.len() as f32;
        for (i, sample) in out.iter_mut().enumerate() {
            // What still rings fades out completely.
            let fade = ((end - i as f32) / (end * 0.2)).min(1.);
            *sample *= fade * tune.peak / loudest;
        }
        out
    }
}

/// Plays sounds while no [`crate::Engine`] runs. The speakers are open only
/// for as long as something plays.
#[derive(Clone)]
pub struct Player {
    playback: Arc<Playback>,
    running: Arc<Mutex<bool>>,
}

impl Default for Player {
    fn default() -> Self {
        // Nobody listens to what was played: there's no microphone here.
        let (blocks, _) = mpsc::channel();
        Self {
            playback: Arc::new(Playback::new(blocks)),
            running: Arc::default(),
        }
    }
}

impl Player {
    pub fn play(&self, sound: Sound) {
        let mut running = self.running.lock().unwrap();
        self.playback.mixer.lock().unwrap().play(sound.samples());
        if !*running {
            let player = self.clone();
            // Sound streams must stay on the thread that opened them.
            let thread = std::thread::Builder::new().name("nerve-sounds".into());
            *running = thread.spawn(move || player.run()).is_ok();
        }
    }

    fn run(&self) {
        let failed = Arc::default();
        let stream = cpal::default_host()
            .default_output_device()
            .ok_or_else(|| anyhow::anyhow!("no speakers"))
            .and_then(|device| open_speakers(&device, self.playback.clone(), Arc::clone(&failed)));
        if let Err(err) = &stream {
            log::info!("can't play a sound: {err:#}");
        }
        let broken = || stream.is_err() || failed.load(std::sync::atomic::Ordering::Relaxed);
        loop {
            while !broken() && self.playback.mixer.lock().unwrap().plays_sounds() {
                std::thread::sleep(Duration::from_millis(30));
            }
            if !broken() {
                // The end is still on its way to the speakers.
                std::thread::sleep(Duration::from_millis(200));
            }
            let mut running = self.running.lock().unwrap();
            let mut mixer = self.playback.mixer.lock().unwrap();
            if broken() {
                mixer.drop_sounds();
            }
            if !mixer.plays_sounds() {
                *running = false;
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How strongly a pure tone is present.
    fn tone(samples: &[f32], hz: f32) -> f32 {
        let (mut re, mut im) = (0., 0.);
        for (i, s) in samples.iter().enumerate() {
            let angle = i as f32 * TAU * hz / RATE as f32;
            re += s * angle.cos();
            im += s * angle.sin();
        }
        re.hypot(im)
    }

    /// The note that is loudest in these samples.
    fn note(samples: &[f32]) -> u8 {
        let loud = |note: u8| tone(samples, 440. * 2f32.powf((note as f32 - 69.) / 12.));
        (55..95)
            .max_by(|a, b| loud(*a).total_cmp(&loud(*b)))
            .unwrap()
    }

    #[test]
    fn sounds_are_short_soft_and_never_click() {
        for sound in Sound::ALL {
            let samples = sound.samples();
            let ms = samples.len() * 1000 / RATE as usize;
            let peak = samples.iter().fold(0f32, |most, s| most.max(s.abs()));
            println!("{sound:?}: {ms} ms, peak {peak:.2}");
            assert!((40..=700).contains(&ms), "{sound:?} lasts {ms} ms");
            assert!((0.05..=0.25).contains(&peak), "{sound:?}: {peak}");
            // A jump at either end would be heard as a click.
            assert!(samples[0].abs() < 0.002, "{sound:?} starts abruptly");
            let end = samples.last().unwrap().abs();
            assert!(end < 0.002, "{sound:?} ends abruptly: {end}");
        }
    }

    #[test]
    fn on_goes_up_and_off_goes_down() {
        for (on, off) in [
            (Sound::Unmuted, Sound::Muted),
            (Sound::Undeafened, Sound::Deafened),
            (Sound::Joined, Sound::Left),
            (Sound::SomeoneJoined, Sound::SomeoneLeft),
            (Sound::StreamStarted, Sound::StreamStopped),
        ] {
            for (sound, up) in [(on, true), (off, false)] {
                let samples = sound.samples();
                let tune = sound.tune();
                let step = (tune.step / 1000. * RATE as f32) as usize;
                let (first, rest) = samples.split_at(step);
                // The last note alone, once the ones before have faded.
                let last = &rest[step * (tune.notes.len() - 2)..][..step];
                let (first, last) = (note(first), note(last));
                assert_eq!(up, first < last, "{sound:?}: {first} to {last}");
            }
        }
        assert!(Sound::TalkKeyDown.tune().notes > Sound::TalkKeyUp.tune().notes);
    }

    /// By hand, on a computer with speakers: `cargo test -p nerve-voice --lib
    /// -- --ignored --nocapture speakers`. Too soft to be heard.
    #[test]
    #[ignore = "opens the real speakers"]
    fn the_real_speakers_open_play_and_close() {
        use std::time::Instant;
        let player = Player::default();
        for round in 1..=3 {
            let whisper: Vec<_> = Sound::Message.samples().iter().map(|s| s / 2000.).collect();
            let length = Duration::from_secs_f32(whisper.len() as f32 / RATE as f32);
            let start = Instant::now();
            {
                let mut running = player.running.lock().unwrap();
                player.playback.mixer.lock().unwrap().play(whisper);
                assert!(!*running, "still open");
                *running = true;
            }
            let thread = {
                let player = player.clone();
                std::thread::spawn(move || player.run())
            };
            let mixer = || player.playback.mixer.lock().unwrap();
            while !mixer().started() {
                assert!(start.elapsed() < Duration::from_secs(2), "never started");
                std::thread::sleep(Duration::from_millis(1));
            }
            let started = start.elapsed();
            thread.join().unwrap();
            let closed = start.elapsed();
            println!("round {round}: starts after {started:?}, closed after {closed:?}");
            assert!(closed >= length, "cut off");
            assert!(!*player.running.lock().unwrap());
        }
    }

    #[test]
    fn no_two_sounds_are_alike() {
        for (i, a) in Sound::ALL.iter().enumerate() {
            for b in &Sound::ALL[i + 1..] {
                assert_ne!(a.tune().notes, b.tune().notes, "{a:?} and {b:?}");
            }
        }
    }
}
