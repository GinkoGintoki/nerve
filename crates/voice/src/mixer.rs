//! Mixes the people you hear into what the speakers play.
//!
//! WebRTC delivers each person's sound in 10 ms pieces on its own clock, the
//! sound card takes it on another. A short queue per person bridges the two:
//! start once 20 ms are waiting, and if the clocks drift until more than 60 ms
//! pile up, skip ahead so the delay never grows.
//!
//! Voices are mono and play on both sides; a shared screen's sound is stereo.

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
    /// Interleaved left/right for stereo slots.
    queue: VecDeque<i16>,
    channels: usize,
    playing: bool,
    volume: f32,
}

impl Mixer {
    /// A place in the mix for one incoming stream.
    /// A mono slot, for a voice.
    pub fn add_slot(&mut self) -> usize {
        self.add(1)
    }

    /// A stereo slot (interleaved left/right), for a shared screen's sound.
    pub fn add_stereo_slot(&mut self) -> usize {
        self.add(2)
    }

    fn add(&mut self, channels: usize) -> usize {
        self.slots.push(Slot {
            queue: VecDeque::with_capacity((LIMIT + 480) * channels),
            channels,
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
    /// Queue sound for a slot (interleaved left/right for a stereo one).
    pub fn push(&mut self, slot: usize, samples: &[i16]) {
        let slot = &mut self.slots[slot];
        let (start, limit) = (START * slot.channels, LIMIT * slot.channels);
        slot.queue.extend(samples);
        if slot.queue.len() > limit {
            let excess = slot.queue.len() - start;
            slot.queue.drain(..excess);
        }
        if slot.queue.len() >= start {
            slot.playing = true;
        }
    }

    /// Fill `out` (interleaved stereo, 48 kHz) with everyone's sound.
    pub fn mix_stereo(&mut self, out: &mut [f32]) {
        out.fill(0.0);
        let frames = out.len() / 2;
        for slot in self.slots.iter_mut().filter(|s| s.playing) {
            let take = frames.min(slot.queue.len() / slot.channels);
            let gain = if self.deafened { 0.0 } else { slot.volume } / 32_768.0;
            if slot.channels == 1 {
                for (pair, s) in out.chunks_exact_mut(2).zip(slot.queue.drain(..take)) {
                    pair[0] += s as f32 * gain;
                    pair[1] += s as f32 * gain;
                }
            } else {
                for (o, s) in out.iter_mut().zip(slot.queue.drain(..take * 2)) {
                    *o += s as f32 * gain;
                }
            }
            if take < frames {
                slot.playing = false; // ran dry: gather 20 ms again
            }
        }
        for sample in out {
            *sample = sample.clamp(-1.0, 1.0);
        }
    }

    /// Fill `out` (mono 48 kHz) with everyone's sound, both sides averaged.
    pub fn mix(&mut self, out: &mut [f32]) {
        let mut stereo = vec![0.0; out.len() * 2];
        self.mix_stereo(&mut stereo);
        for (o, pair) in out.iter_mut().zip(stereo.chunks_exact(2)) {
            *o = (pair[0] + pair[1]) / 2.0;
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
    fn stereo_keeps_its_sides_and_voices_play_on_both() {
        let mut mixer = Mixer::default();
        let (voice, screen) = (mixer.add_slot(), mixer.add_stereo_slot());
        mixer.push(voice, &[8_192; 960]);
        let left_only: Vec<i16> = (0..1_920)
            .map(|n| if n % 2 == 0 { 16_384 } else { 0 })
            .collect();
        mixer.push(screen, &left_only);
        let mut out = [0.0; 960];
        mixer.mix_stereo(&mut out);
        for pair in out.chunks_exact(2) {
            assert_eq!(pair, [0.75, 0.25]);
        }
        // Stereo waits for 20 ms too, counted per side.
        let late = mixer.add_stereo_slot();
        mixer.push(late, &[16_384; 960]);
        mixer.mix_stereo(&mut out);
        assert_eq!(out[0], 0.75, "10 ms of stereo isn't enough to start");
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
