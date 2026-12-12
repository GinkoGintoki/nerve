//! Makes sure a stream gets the network it needs.
//!
//! WebRTC estimates how much the network takes and encodes to fit. While
//! only voice goes out, and after any hiccup, the estimate falls to about
//! what was just being sent, and then grows by only 8% a second even if the
//! line is empty: a second stream was seen starting at 94 kbps and taking
//! 30 s to look good again. WebRTC does measure the line with a short burst
//! when its limit goes up, so while a stream gets too little, [`Room`] says
//! when to do that.

use std::time::{Duration, Instant};

/// How often to look.
pub const CHECK_EVERY: Duration = Duration::from_millis(250);
/// After a measurement that didn't help, wait this long, then twice as long…
const FIRST_PAUSE: Duration = Duration::from_millis(500);
/// …up to this: a burst is about 20 kB, a lot for a line that is really slow.
const LONGEST_PAUSE: Duration = Duration::from_secs(16);

pub struct Room {
    /// Bits per second.
    needs: u64,
    pause: Duration,
    next: Instant,
}

impl Room {
    pub fn new(needs: u64, now: Instant) -> Self {
        Self {
            needs,
            pause: FIRST_PAUSE,
            next: now,
        }
    }

    /// The bits per second to measure up to, if it's time to measure, given
    /// the current estimate.
    pub fn check(&mut self, estimate: u64, now: Instant) -> Option<u64> {
        if estimate >= self.needs {
            self.pause = FIRST_PAUSE;
            return None;
        }
        if now < self.next {
            return None;
        }
        self.next = now + self.pause;
        self.pause = (self.pause * 2).min(LONGEST_PAUSE);
        // WebRTC takes a little off what it measures.
        Some(self.needs * 5 / 4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// When `room` measures over `seconds`, in ms, with a steady estimate.
    fn measurements(room: &mut Room, start: Instant, estimate: u64, seconds: u32) -> Vec<u128> {
        (0..seconds * 4)
            .map(|n| start + CHECK_EVERY * n)
            .filter(|&now| room.check(estimate, now).is_some())
            .map(|now| (now - start).as_millis())
            .collect()
    }

    #[test]
    fn measures_at_once_and_then_ever_less_often() {
        let start = Instant::now();
        let mut room = Room::new(6_000_000, start);
        let times = measurements(&mut room, start, 1_000_000, 64);
        assert_eq!(
            times,
            [0, 500, 1500, 3500, 7500, 15500, 31500, 47500, 63500]
        );
    }

    #[test]
    fn quiet_while_there_is_enough_and_quick_after_the_next_hiccup() {
        let start = Instant::now();
        let mut room = Room::new(6_000_000, start);
        measurements(&mut room, start, 1_000_000, 20);
        let later = start + Duration::from_secs(60);
        assert_eq!(measurements(&mut room, later, 7_000_000, 20), [0; 0]);
        let hiccup = later + Duration::from_secs(60);
        let times = measurements(&mut room, hiccup, 500_000, 2);
        assert_eq!(times, [0, 500, 1500]);
    }

    #[test]
    fn measures_a_bit_more_than_needed() {
        let now = Instant::now();
        let limit = Room::new(6_000_000, now).check(0, now).unwrap();
        assert!(limit > 6_500_000 && limit < 8_000_000, "{limit}");
    }
}
