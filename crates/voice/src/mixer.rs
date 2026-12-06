//! Mixes the people you hear into what the speakers play.
//!
//! WebRTC delivers each person's sound in 10 ms pieces on its own clock, the
//! sound card takes it on another. A short queue per person bridges the two:
//! start once 20 ms are waiting, and if the clocks drift until more than 60 ms
//! pile up, skip ahead so the delay never grows.

use std::collections::VecDeque;

const START: usize = 48 * 20;
const LIMIT: usize = 48 * 60;

#[derive(Default)]
pub struct Mixer {
    slots: Vec<Slot>,
    /// Hear nobody (sound is still taken from the queues, and dropped).
    pub deafened: bool,
}

struct Slot {
    queue: VecDeque<i16>,
    playing: bool,
    volume: f32,
}

impl Mixer {
    /// A place in the mix for one incoming stream.
    pub fn add_slot(&mut self) -> usize {
        self.slots.push(Slot {
            queue: VecDeque::with_capacity(LIMIT + 480),
            playing: false,
            volume: 1.0,
        });
        self.slots.len() - 1
    }

    /// Someone else will be heard in this slot from now on.
    pub fn reset_slot(&mut self, slot: usize, volume: f32) {
        let slot = &mut self.slots[slot];
        slot.queue.clear();
        slot.playing = false;
        slot.volume = volume;
    }

    pub fn set_volume(&mut self, slot: usize, volume: f32) {
        self.slots[slot].volume = volume;
    }

    /// Add received mono 48 kHz sound.
    pub fn push(&mut self, slot: usize, samples: &[i16]) {
        let slot = &mut self.slots[slot];
        slot.queue.extend(samples);
        if slot.queue.len() > LIMIT {
            let excess = slot.queue.len() - START;
            slot.queue.drain(..excess);
        }
        if slot.queue.len() >= START {
            slot.playing = true;
        }
    }

    /// Fill `out` (mono 48 kHz) with everyone's sound.
    pub fn mix(&mut self, out: &mut [f32]) {
        out.fill(0.0);
        for slot in self.slots.iter_mut().filter(|s| s.playing) {
            let take = out.len().min(slot.queue.len());
            let gain = if self.deafened { 0.0 } else { slot.volume };
            for (o, s) in out.iter_mut().zip(slot.queue.drain(..take)) {
                *o += s as f32 / 32_768.0 * gain;
            }
            if take < out.len() {
                slot.playing = false; // ran dry: gather 20 ms again
            }
        }
        for sample in out {
            *sample = sample.clamp(-1.0, 1.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voices_add_up_with_their_volumes() {
        let mut mixer = Mixer::default();
        let (a, b) = (mixer.add_slot(), mixer.add_slot());
        mixer.set_volume(b, 0.5);
        mixer.push(a, &[8_192; 960]);
        mixer.push(b, &[8_192; 960]);
        let mut out = [0.0; 480];
        mixer.mix(&mut out);
        assert!(out.iter().all(|s| (s - 0.375).abs() < 1e-6));

        mixer.deafened = true;
        mixer.mix(&mut out);
        assert_eq!(out, [0.0; 480]);
    }

    #[test]
    fn loud_crowds_clip_instead_of_wrapping() {
        let mut mixer = Mixer::default();
        for _ in 0..4 {
            let slot = mixer.add_slot();
            mixer.push(slot, &[30_000; 960]);
        }
        let mut out = [0.0; 480];
        mixer.mix(&mut out);
        assert_eq!(out, [1.0; 480]);
    }

    #[test]
    fn waits_for_20_ms_before_starting_and_after_running_dry() {
        let mut mixer = Mixer::default();
        let slot = mixer.add_slot();
        let mut out = [0.0; 480];
        mixer.push(slot, &[1_000; 480]);
        mixer.mix(&mut out);
        assert_eq!(out, [0.0; 480], "only 10 ms waiting");
        mixer.push(slot, &[1_000; 480]);
        for _ in 0..2 {
            mixer.mix(&mut out);
            assert!(out.iter().all(|s| *s > 0.0));
        }
        mixer.mix(&mut out); // dry
        mixer.push(slot, &[1_000; 480]);
        mixer.mix(&mut out);
        assert_eq!(out, [0.0; 480]);
    }

    #[test]
    fn delay_never_grows_past_60_ms() {
        let mut mixer = Mixer::default();
        let slot = mixer.add_slot();
        for _ in 0..1000 {
            mixer.push(slot, &[1; 480]);
            assert!(mixer.slots[slot].queue.len() <= LIMIT);
        }
    }

    #[test]
    fn a_new_person_doesnt_play_the_old_ones_leftovers() {
        let mut mixer = Mixer::default();
        let slot = mixer.add_slot();
        mixer.push(slot, &[1_000; 1_920]);
        mixer.reset_slot(slot, 1.0);
        let mut out = [0.0; 480];
        mixer.mix(&mut out);
        assert_eq!(out, [0.0; 480]);
    }
}
