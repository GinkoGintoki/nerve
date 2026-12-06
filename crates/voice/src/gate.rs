//! Decides, for every 10 ms of microphone sound, whether it's sent.

use serde::{Deserialize, Serialize};

/// Keep sending this many 10 ms frames after the voice gets quiet, so word
/// endings and short pauses aren't cut off.
const VOICE_HOLD: u32 = 30;
/// The same for letting go of the push-to-talk key.
const KEY_HOLD: u32 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TalkMode {
    /// Send whenever the microphone is louder than the threshold.
    #[default]
    VoiceActivity,
    /// Send while a key is held.
    PushToTalk,
}

/// Loudness of a frame in dBFS: 0 is the loudest possible, -100 is silence.
pub fn level_db(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return -100.0;
    }
    let sum: f64 = samples.iter().map(|&s| (s as f64).powi(2)).sum();
    let rms = (sum / samples.len() as f64).sqrt() / 32_768.0;
    (20.0 * rms.max(1e-5).log10()) as f32
}

#[derive(Debug, Default)]
pub struct Gate {
    hold: u32,
}

impl Gate {
    /// Whether this frame goes out.
    pub fn push(&mut self, mode: TalkMode, loud_enough: bool, key_held: bool, muted: bool) -> bool {
        if muted {
            self.hold = 0;
            return false;
        }
        let (active, hold) = match mode {
            TalkMode::VoiceActivity => (loud_enough, VOICE_HOLD),
            TalkMode::PushToTalk => (key_held, KEY_HOLD),
        };
        if active {
            self.hold = hold;
            return true;
        }
        // Switching modes must not leave a longer hold behind.
        self.hold = self.hold.min(hold);
        if self.hold == 0 {
            return false;
        }
        self.hold -= 1;
        true
    }
}

/// Apply the gate to one frame, fading in and out so it never clicks.
pub fn apply(samples: &mut [i16], was_open: bool, open: bool) {
    let len = samples.len() as f32;
    match (was_open, open) {
        (true, true) => {}
        (false, false) => samples.fill(0),
        (_, opening) => {
            for (i, sample) in samples.iter_mut().enumerate() {
                let up = i as f32 / len;
                let gain = if opening { up } else { 1.0 - up };
                *sample = (*sample as f32 * gain) as i16;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use TalkMode::{PushToTalk, VoiceActivity};

    #[test]
    fn levels() {
        assert_eq!(level_db(&[0; 480]), -100.0);
        assert!(level_db(&[i16::MAX; 480]).abs() < 0.01);
        let half = level_db(&[16_384; 480]);
        assert!((half + 6.02).abs() < 0.05, "{half}");
    }

    #[test]
    fn voice_activity_opens_at_once_and_holds_through_pauses() {
        let mut gate = Gate::default();
        assert!(!gate.push(VoiceActivity, false, false, false));
        assert!(!gate.push(VoiceActivity, false, true, false), "key ignored");
        assert!(gate.push(VoiceActivity, true, false, false));
        let held = (0..100)
            .take_while(|_| gate.push(VoiceActivity, false, false, false))
            .count();
        assert_eq!(held, 30, "300 ms");
    }

    #[test]
    fn push_to_talk_follows_the_key_only() {
        let mut gate = Gate::default();
        assert!(!gate.push(PushToTalk, true, false, false), "loud, no key");
        assert!(gate.push(PushToTalk, false, true, false), "quiet, key");
        let held = (0..100)
            .take_while(|_| gate.push(PushToTalk, true, false, false))
            .count();
        assert_eq!(held, 20, "200 ms");
    }

    #[test]
    fn mute_wins_immediately() {
        for mode in [VoiceActivity, PushToTalk] {
            let mut gate = Gate::default();
            assert!(gate.push(mode, true, true, false));
            assert!(!gate.push(mode, true, true, true));
            assert!(!gate.push(mode, false, false, false), "no leftover hold");
        }
    }

    #[test]
    fn closed_frames_are_silent_and_edges_fade() {
        let mut frame = [1000i16; 480];
        apply(&mut frame, true, true);
        assert_eq!(frame, [1000; 480]);
        apply(&mut frame, true, false);
        assert_eq!(frame[0], 1000);
        assert!(frame[479] < 5 && frame.windows(2).all(|w| w[0] >= w[1]));
        apply(&mut frame, false, false);
        assert_eq!(frame, [0; 480]);
        let mut frame = [1000i16; 480];
        apply(&mut frame, false, true);
        assert_eq!(frame[0], 0);
        assert!(frame[479] > 990);
    }
}
