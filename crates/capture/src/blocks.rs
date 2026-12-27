//! Cuts recorded sound into the 10 ms pieces WebRTC takes, and fills the
//! quiet: some systems record nothing while nothing plays, but a stream whose
//! sound stops and starts again makes viewers' apps build up delay.

use std::time::{Duration, Instant};

use crate::{BLOCK, RATE};

/// Longer than systems take between two deliveries (10-20 ms).
const QUIET: Duration = Duration::from_millis(40);

pub struct Blocks<F> {
    /// Interleaved left/right, less than a whole block.
    pending: Vec<i16>,
    /// Until when there is sound, recorded or filled in.
    until: Instant,
    on_block: F,
}

impl<F: FnMut(&[i16])> Blocks<F> {
    pub fn new(now: Instant, on_block: F) -> Self {
        Self {
            pending: Vec::with_capacity(BLOCK * 4),
            until: now,
            on_block,
        }
    }

    /// Recorded sound: left/right pairs, interleaved.
    pub fn push(&mut self, stereo: &[i16], now: Instant) {
        if !stereo.is_empty() {
            self.until = now;
            self.add(stereo);
        }
    }

    /// Nothing was recorded just now.
    pub fn quiet(&mut self, now: Instant) {
        let step = Duration::from_secs(1) * (BLOCK as u32 / 2) / RATE;
        while now.saturating_duration_since(self.until) > QUIET {
            self.until += step;
            self.add(&[0; BLOCK]);
        }
    }

    fn add(&mut self, stereo: &[i16]) {
        self.pending.extend_from_slice(stereo);
        let mut blocks = self.pending.chunks_exact(BLOCK);
        for block in &mut blocks {
            (self.on_block)(block);
        }
        let rest = blocks.remainder().len();
        self.pending.drain(..self.pending.len() - rest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;

    #[test]
    fn odd_sized_deliveries_become_even_blocks_without_losing_a_sample() {
        let mut out = Vec::new();
        let now = Instant::now();
        let mut blocks = Blocks::new(now, |block: &[i16]| {
            assert_eq!(block.len(), BLOCK);
            out.extend_from_slice(block);
        });
        let sound: Vec<i16> = (0..BLOCK as i16 * 7).collect();
        for part in sound.chunks(334) {
            blocks.push(part, now);
        }
        assert_eq!(out, sound);
    }

    #[test]
    fn quiet_times_are_filled_with_as_much_silence() {
        let mut count = 0;
        let start = Instant::now();
        let mut blocks = Blocks::new(start, |block: &[i16]| {
            assert!(block.iter().all(|s| *s == 0));
            count += 1;
        });
        // A second of nothing, looked at every 20 ms.
        for n in 0..=50 {
            blocks.quiet(start + MS(n * 20));
        }
        // All but the 40 ms it waits for sound that is merely late.
        assert_eq!(count, 96);
    }

    #[test]
    fn steady_sound_gets_no_silence_in_between() {
        let mut quiet_blocks = 0;
        let start = Instant::now();
        let mut blocks = Blocks::new(start, |block: &[i16]| {
            quiet_blocks += block.iter().all(|s| *s == 0) as u32;
        });
        for n in 0..100 {
            let now = start + MS(n * 20);
            blocks.quiet(now);
            blocks.push(&[1; BLOCK * 2], now);
            blocks.quiet(now + MS(10));
        }
        assert_eq!(quiet_blocks, 0);
    }
}
