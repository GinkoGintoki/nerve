//! Makes sure a stream gets the network it needs.
//!
//! WebRTC estimates how much the network takes and encodes to fit. While
//! only voice goes out, and after any hiccup, the estimate falls to about
//! what was just being sent, and then grows by only 8% a second even if the
//! line is empty: a second stream was seen starting at 94 kbps and taking
//! 30 s to look good again. WebRTC does measure the line with a short burst
//! when its limit goes up, so while a stream gets too little, [`Room`] says
//! when to do that.
//!
//! The first pictures of a stream are such a hiccup themselves: a full one
//! comes in a burst, WebRTC takes that for a congested network, and goes down
//! to what was sent until then, voice. A tenth of a second later it's back,
//! but by then the software encoder has skipped up to half a second. So a
//! stream begins with [`START`], in which the estimate may not fall.

use std::time::{Duration, Instant};

/// How often to look.
pub const CHECK_EVERY: Duration = Duration::from_millis(250);
/// So long the network has to take a new stream, whatever WebRTC makes of it.
/// If it really can't, what's too much waits in the router meanwhile.
const START: Duration = Duration::from_secs(1);
/// After a measurement that didn't help, wait this long, then twice as long…
const FIRST_PAUSE: Duration = Duration::from_millis(500);
/// …up to this: a burst is about 20 kB, a lot for a line that is really slow.
const LONGEST_PAUSE: Duration = Duration::from_secs(16);

pub struct Room {
    /// Bits per second.
    needs: u64,
    /// When the stream's start is over, until it is.
    start_ends: Option<Instant>,
    pause: Duration,
    next: Instant,
}

impl Room {
    pub fn new(needs: u64, now: Instant) -> Self {
        Self {
            needs,
            start_ends: Some(now + START),
            pause: FIRST_PAUSE,
            next: now,
        }
    }

    pub fn needs(&self) -> u64 {
        self.needs
    }

    /// Whether the estimate may fall from now on; says so once.
    pub fn start_is_over(&mut self, now: Instant) -> bool {
        self.start_ends.take_if(|end| now >= *end).is_some()
    }

    /// The bits per second to measure up to, if it's time to measure, given
    /// the current estimate.
    pub fn check(&mut self, estimate: u64, now: Instant) -> Option<u64> {
        if estimate >= self.needs || self.start_ends.is_some() {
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

    /// For a stream that has been going for a while.
    fn room(needs: u64, now: Instant) -> Room {
        let mut room = Room::new(needs, now);
        assert!(room.start_is_over(now + START));
        room
    }

    #[test]
    fn leaves_the_start_of_a_stream_alone() {
        let start = Instant::now();
        let mut room = Room::new(6_000_000, start);
        let soon = start + START / 2;
        assert_eq!(room.check(100_000, soon), None);
        assert!(!room.start_is_over(soon));
        assert!(room.start_is_over(start + START));
        assert!(!room.start_is_over(start + START), "said twice");
        assert!(room.check(100_000, start + START).is_some());
    }

    #[test]
    fn measures_at_once_and_then_ever_less_often() {
        let start = Instant::now();
        let mut room = room(6_000_000, start);
        let times = measurements(&mut room, start, 1_000_000, 64);
        assert_eq!(
            times,
            [0, 500, 1500, 3500, 7500, 15500, 31500, 47500, 63500]
        );
    }

    #[test]
    fn quiet_while_there_is_enough_and_quick_after_the_next_hiccup() {
        let start = Instant::now();
        let mut room = room(6_000_000, start);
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
        let limit = room(6_000_000, now).check(0, now).unwrap();
        assert!(limit > 6_500_000 && limit < 8_000_000, "{limit}");
    }
}
