//! Encoding the shared picture outside of WebRTC.
//!
//! On Windows WebRTC only knows how to encode on the processor. There
//! [`nerve_capture::encoder`] has the graphics card do it, and WebRTC just
//! sends the finished pictures. [`Own`] sits between the two: it passes on
//! WebRTC's wishes (a full picture, another bitrate) and opens the encoder
//! again when the shared window changes its size.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use libwebrtc::native::yuv_helper;
use libwebrtc::video_frame::{
    EncodedFrameType, EncodedVideoCodec, EncodedVideoFrame, FrameMetadata, I420Buffer, VideoBuffer,
};
use libwebrtc::video_source::VideoResolution;
use libwebrtc::video_source::native::NativeVideoSource;
pub use nerve_capture::encoder::{Encoded, Event, Fill, Format, OnEvent};
use nerve_capture::encoder::{Encoder, Kind, find};
use tokio::sync::mpsc::UnboundedSender;

use crate::stream::{Quality, wall_clock_us};

/// While a window is being resized, every picture has another size. Opening
/// the encoder takes too long to do it each time, so wait for the last one.
const SETTLED: Duration = Duration::from_millis(250);
/// WebRTC adjusts the bitrate many times a second, mostly by very little.
const WORTH_CHANGING: f64 = 0.05;
/// Seconds that the stream may run ahead of its bitrate before pictures are
/// left out. A full picture takes about a fifth.
const AHEAD: f64 = 0.5;
/// Good encoders are a few percent over for long, too. That's no reason to
/// leave out a picture every second: it would be seen, and WebRTC copes.
const TOLERATED: f64 = 1.1;
/// Seconds without a picture at most, because WebRTC tells its wishes only
/// when it's handed one: that it wants more again, or that somebody came to
/// watch and needs a full picture.
const LONGEST_GAP: f64 = 0.5;

/// A kind of encoder that can be opened. The real ones are found by
/// themselves; tests bring a pretended one.
pub trait Encoders: Send + Sync {
    /// For the log.
    fn name(&self) -> &str;
    fn on_graphics_card(&self) -> bool;
    fn open(&self, format: Format, on_event: OnEvent) -> anyhow::Result<Box<dyn Encode>>;
}

/// An open encoder, until dropped.
pub trait Encode: Send {
    /// Encode a picture, as a full one if a viewer needs it.
    fn encode(&self, picture: Fill, time_us: i64, full: bool);
    fn set_bitrate(&self, bitrate: u32);
}

/// An encoder of this computer, outside WebRTC.
struct System {
    kind: Kind,
    name: String,
}

impl Encoders for System {
    fn name(&self) -> &str {
        &self.name
    }

    fn on_graphics_card(&self) -> bool {
        self.kind == Kind::GraphicsCard
    }

    fn open(&self, format: Format, on_event: OnEvent) -> anyhow::Result<Box<dyn Encode>> {
        let encoder = Encoder::open(self.kind, &self.name, format, on_event)?;
        Ok(Box::new(encoder))
    }
}

impl Encode for Encoder {
    fn encode(&self, picture: Fill, time_us: i64, full: bool) {
        Encoder::encode(self, picture, time_us, full);
    }

    fn set_bitrate(&self, bitrate: u32) {
        Encoder::set_bitrate(self, bitrate);
    }
}

/// What was found for a quality, so that only the first share has to look.
static FOUND: Mutex<Vec<(Quality, Option<String>)>> = Mutex::new(Vec::new());

/// The encoder to use instead of WebRTC's, if there is one that works.
/// `webrtc_can`: WebRTC itself reaches the graphics card. Takes a moment.
pub(crate) fn choose(webrtc_can: bool, quality: Quality) -> Option<Arc<dyn Encoders>> {
    let kind = match std::env::var("NERVE_VIDEO_ENCODER").as_deref() {
        Ok("software") => return None,
        // For checks: Windows' own encoder, which needs no graphics card.
        Ok("windows") => Kind::Processor,
        _ if webrtc_can => return None,
        _ => Kind::GraphicsCard,
    };
    let mut found = FOUND.lock().unwrap();
    let known = found.iter().find(|f| f.0 == quality).map(|f| f.1.clone());
    let name = known.unwrap_or_else(|| {
        // The usual shape; a window's own size is tried when it's opened.
        let format = Format {
            width: (quality.max_height * 16 / 9) & !1,
            height: quality.max_height,
            fps: quality.fps,
            bitrate: quality.max_bitrate as u32,
        };
        let name = match find(kind, format) {
            Ok(name) => {
                log::info!("{quality:?} will be encoded by {name}");
                Some(name)
            }
            Err(err) => {
                log::info!("{quality:?} will be encoded by the processor: {err:#}");
                None
            }
        };
        found.push((quality, name.clone()));
        name
    });
    Some(Arc::new(System { kind, name: name? }))
}

/// It failed while in use. Maybe only this once (a window of an odd size, a
/// driver being updated), so the next share tries it out again.
pub(crate) fn forget(quality: Quality) {
    FOUND.lock().unwrap().retain(|f| f.0 != quality);
}

/// Encodes one shared screen and hands the result to WebRTC.
pub(crate) struct Own {
    encoders: Arc<dyn Encoders>,
    /// Leads to WebRTC's sending section.
    finished: NativeVideoSource,
    fps: u32,
    max_bitrate: u32,
    /// What WebRTC wants now.
    bitrate: u32,
    /// The next picture has to be a full one, whatever WebRTC says.
    full_next: bool,
    budget: Budget,
    open: Option<(Format, Box<dyn Encode>)>,
    /// Goes up with each opened encoder: pictures that an older one still
    /// had in the works don't fit the new one's.
    current: Arc<Mutex<u32>>,
    /// Pictures started to come in this size, and when.
    resized: Option<((u32, u32), Instant)>,
    /// When the stream's clock started.
    started_us: u64,
    /// Told once why nothing can be encoded any more.
    broken: UnboundedSender<String>,
    is_broken: bool,
}

impl Own {
    pub fn new(
        encoders: Arc<dyn Encoders>,
        finished: NativeVideoSource,
        quality: Quality,
        broken: UnboundedSender<String>,
    ) -> Self {
        Self {
            encoders,
            finished,
            fps: quality.fps,
            max_bitrate: quality.max_bitrate as u32,
            bitrate: quality.max_bitrate as u32,
            full_next: false,
            budget: Budget::default(),
            open: None,
            current: Arc::default(),
            resized: None,
            started_us: wall_clock_us(),
            broken,
            is_broken: false,
        }
    }

    /// Somebody came to watch after nobody did. Without this they'd wait one
    /// picture longer, because WebRTC tells its wishes only when it's handed
    /// one, and what it wished last is out of date.
    pub fn start_over(&mut self) {
        let _ = self.finished.take_rate_control_request();
        self.full_next = true;
        self.bitrate = self.max_bitrate;
        if let Some((_, encoder)) = &self.open {
            encoder.set_bitrate(self.bitrate);
        }
    }

    /// `time_us` counts from when the stream started.
    pub fn push(&mut self, picture: I420Buffer, time_us: i64) {
        if self.is_broken || !self.fits((picture.width(), picture.height())) {
            return;
        }
        let Some((_, encoder)) = &self.open else {
            return;
        };
        if let Some(wish) = self.finished.take_rate_control_request() {
            let wish = wish.target_bitrate_bps as u32;
            let change = (wish as f64 / self.bitrate as f64 - 1.0).abs();
            // Nothing at all means: the stream is paused.
            if wish > 0 && change > WORTH_CHANGING {
                self.bitrate = wish;
                encoder.set_bitrate(wish);
            }
        }
        if !self.budget.allows_another(self.bitrate, time_us) {
            return;
        }
        let asked = self.finished.take_keyframe_request();
        let full = std::mem::take(&mut self.full_next) || asked;
        let fill = Box::new(move |out: &mut [u8]| to_nv12(&picture, out));
        encoder.encode(fill, time_us, full);
    }

    /// Whether the encoder takes pictures of this size, after opening it
    /// again if need be.
    fn fits(&mut self, size: (u32, u32)) -> bool {
        let opened = self.open.as_ref().map(|(f, _)| (f.width, f.height));
        if opened == Some(size) {
            self.resized = None;
            return true;
        }
        if opened.is_some() {
            match self.resized {
                Some((seen, since)) if seen == size => {
                    if since.elapsed() < SETTLED {
                        return false;
                    }
                }
                _ => {
                    self.resized = Some((size, Instant::now()));
                    return false;
                }
            }
        }
        self.resized = None;
        if let Err(err) = self.reopen(size) {
            self.is_broken = true;
            let _ = self.broken.send(format!("{err:#}"));
            return false;
        }
        true
    }

    fn reopen(&mut self, (width, height): (u32, u32)) -> anyhow::Result<()> {
        // First: some graphics cards encode only a few streams at a time.
        self.open = None;
        let mine = {
            let mut current = self.current.lock().unwrap();
            *current += 1;
            *current
        };
        let format = Format {
            width,
            height,
            fps: self.fps,
            bitrate: self.max_bitrate,
        };
        let current = self.current.clone();
        let sent = self.budget.sent.clone();
        let (finished, broken) = (self.finished.clone(), self.broken.clone());
        let started_us = self.started_us;
        let on_event = move |event| {
            // Held while sending, so that no newer encoder comes in between.
            let current = current.lock().unwrap();
            if *current != mine {
                return;
            }
            match event {
                Event::Picture(picture) => {
                    let bits = picture.data.len() as u64 * 8;
                    sent.fetch_add(bits, Ordering::Relaxed);
                    send(&finished, &picture, (width, height), started_us);
                }
                Event::Failed(why) => drop(broken.send(why)),
            }
        };
        let encoder = self.encoders.open(format, Box::new(on_event))?;
        if self.bitrate != self.max_bitrate {
            encoder.set_bitrate(self.bitrate);
        }
        log::info!("{} encodes {format:?}", self.encoders.name());
        self.open = Some((format, encoder));
        Ok(())
    }
}

/// Leaves out pictures when the encoder sends more than it should: with
/// enough movement, every encoder has a size below which it can't go (an RTX
/// 5070 Ti: 5.4 Mbit/s at 1440p60), and not every driver obeys. Otherwise
/// viewers would see the stream later and later. It must happen before
/// encoding, because each picture builds on the one before; WebRTC, which
/// does this for its own encoders, can't do it here.
#[derive(Default)]
struct Budget {
    /// Bits that came out of the encoder and aren't in `ahead` yet.
    sent: Arc<AtomicU64>,
    /// Bits sent that the bitrate hasn't covered yet.
    ahead: f64,
    /// That `ahead` was counted with.
    bitrate: u32,
    /// Of the last picture that was offered.
    time_us: i64,
    offered: u32,
    left_out: u32,
}

impl Budget {
    fn allows_another(&mut self, bitrate: u32, time_us: i64) -> bool {
        let passed = (time_us - self.time_us).max(0) as f64 / 1e6;
        self.time_us = time_us;
        self.ahead += self.sent.swap(0, Ordering::Relaxed) as f64;
        // What was sent before was right for the bitrate of then. Right after
        // a full picture WebRTC often wants next to nothing (30 kbit/s) until
        // the network has taken it: covering it with that would take seconds.
        if bitrate < self.bitrate {
            self.ahead *= bitrate as f64 / self.bitrate as f64;
        }
        self.bitrate = bitrate;
        let (bitrate, covered) = (bitrate as f64, bitrate as f64 * TOLERATED);
        self.ahead = self.ahead.min(bitrate * AHEAD + covered * LONGEST_GAP);
        self.ahead = (self.ahead - covered * passed).max(0.0);
        let allowed = self.ahead <= bitrate * AHEAD;
        self.offered += 1;
        self.left_out += !allowed as u32;
        allowed
    }
}

impl Drop for Own {
    fn drop(&mut self) {
        *self.current.lock().unwrap() += 1;
        let Budget {
            offered, left_out, ..
        } = self.budget;
        if left_out > 0 {
            log::info!("{left_out} of {offered} pictures were left out to keep the bitrate");
        }
    }
}

fn send(to: &NativeVideoSource, picture: &Encoded, (width, height): (u32, u32), started_us: u64) {
    to.capture_encoded_frame(&EncodedVideoFrame {
        codec: EncodedVideoCodec::H264,
        payload: &picture.data,
        timestamp_us: picture.time_us,
        frame_type: if picture.full {
            EncodedFrameType::Key
        } else {
            EncodedFrameType::Delta
        },
        resolution: VideoResolution { width, height },
        // Travels with the frame, so viewers can measure the delay.
        frame_metadata: Some(FrameMetadata {
            user_timestamp: Some(started_us.saturating_add_signed(picture.time_us)),
            frame_id: None,
            user_data: None,
        }),
    });
}

/// Into the format that graphics cards take: the same, but with both colors
/// side by side.
fn to_nv12(picture: &I420Buffer, out: &mut [u8]) {
    let (width, height) = (picture.width(), picture.height());
    let (y, u, v) = picture.data();
    let (sy, su, sv) = picture.strides();
    let (out_y, out_uv) = out.split_at_mut((width * height) as usize);
    yuv_helper::i420_to_nv12(
        y,
        sy,
        u,
        su,
        v,
        sv,
        out_y,
        width,
        out_uv,
        width,
        width as i32,
        height as i32,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pictures of 60 a second that go to the encoder in 10 s when each takes
    /// `bits`, and every 100th, a full one, `full` bits.
    fn encoded(bitrate: u32, bits: u64, full: u64) -> (u32, f64) {
        let mut budget = Budget::default();
        let (mut count, mut total) = (0, 0);
        for n in 0..600 {
            if budget.allows_another(bitrate, n * 1_000_000 / 60) {
                let bits = if count % 100 == 0 { full } else { bits };
                budget.sent.fetch_add(bits, Ordering::Relaxed);
                count += 1;
                total += bits;
            }
        }
        (count, total as f64 / 10.0 / bitrate as f64)
    }

    #[test]
    fn pictures_are_left_out_only_when_the_encoder_sends_too_much() {
        // 10 Mbit/s with full pictures of 150 KB, and 5% more than asked.
        let (count, part) = encoded(10_000_000, 165_000, 1_200_000);
        assert_eq!(count, 600);
        assert!(part > 1.04, "{part} of the bitrate");
        // The least an RTX 5070 Ti manages, on a network that takes 3 Mbit/s.
        let (count, part) = encoded(3_000_000, 90_000, 150_000);
        assert!((330..400).contains(&count), "{count} pictures");
        assert!(part < 1.2, "{part} of the bitrate");
        // A driver that doesn't obey at all.
        let (count, part) = encoded(1_000_000, 200_000, 1_200_000);
        assert!((20..60).contains(&count), "{count} pictures");
        assert!(part < 1.3, "{part} of the bitrate");
    }

    #[test]
    fn a_sudden_low_bitrate_doesnt_stop_the_pictures() {
        let mut budget = Budget::default();
        assert!(budget.allows_another(2_000_000, 0));
        // Two full pictures, and then WebRTC wants next to nothing.
        budget.sent.fetch_add(600_000, Ordering::Relaxed);
        let mut allowed = vec![];
        for time_us in (1..=300).map(|n| n * 1_000_000 / 30) {
            if budget.allows_another(30_000, time_us) {
                // Far too much for that.
                budget.sent.fetch_add(100_000, Ordering::Relaxed);
                allowed.push(time_us);
            }
        }
        assert_eq!(allowed[0], 33_333);
        let longest = allowed.windows(2).map(|two| two[1] - two[0]).max();
        assert!(longest < Some(600_000), "none for {longest:?} µs");
        assert!(allowed.len() < 25, "{} pictures", allowed.len());
    }

    /// Notes what it's told, and makes pictures of 100 KB whatever that is.
    #[derive(Clone, Default)]
    struct Stubborn(Arc<Mutex<(Vec<u32>, u32)>>);

    struct OpenStubborn(Stubborn, Mutex<OnEvent>);

    impl Encoders for Stubborn {
        fn name(&self) -> &str {
            "Stubborn"
        }

        fn on_graphics_card(&self) -> bool {
            true
        }

        fn open(&self, format: Format, on_event: OnEvent) -> anyhow::Result<Box<dyn Encode>> {
            self.0.lock().unwrap().0.push(format.bitrate);
            Ok(Box::new(OpenStubborn(self.clone(), Mutex::new(on_event))))
        }
    }

    impl Encode for OpenStubborn {
        fn encode(&self, _: Fill, time_us: i64, full: bool) {
            self.0.0.lock().unwrap().1 += 1;
            let data = vec![0; 100_000];
            self.1.lock().unwrap()(Event::Picture(Encoded {
                data,
                full,
                time_us,
            }));
        }

        fn set_bitrate(&self, bitrate: u32) {
            self.0.0.lock().unwrap().0.push(bitrate);
        }
    }

    #[test]
    fn an_encoder_that_sends_too_much_gets_fewer_pictures() {
        let card = Stubborn::default();
        let finished = NativeVideoSource::new_encoded(VideoResolution {
            width: 64,
            height: 64,
        });
        let (broken, _) = tokio::sync::mpsc::unbounded_channel();
        let quality = Quality::HD_30;
        let mut own = Own::new(Arc::new(card.clone()), finished, quality, broken);
        // As if WebRTC had lowered it before the window was resized.
        own.bitrate = 2_000_000;
        for n in 0..300 {
            own.push(I420Buffer::new(64, 64), n * 1_000_000 / 30);
        }
        let (told, pictures) = card.0.lock().unwrap().clone();
        // Opened for the most it may ever send: that sets its buffer's size.
        assert_eq!(told, [quality.max_bitrate as u32, 2_000_000]);
        // 10 s at 2 Mbit/s are 25 such pictures; a little more is tolerated.
        assert!((25..=31).contains(&pictures), "{pictures} pictures");
    }

    #[test]
    fn colors_end_up_where_graphics_cards_expect_them() {
        // Wider inside than the picture, as WebRTC's buffers may be.
        let mut picture = I420Buffer::with_strides(6, 4, 16, 8, 8);
        let (y, u, v) = picture.data_mut();
        for (plane, stride, start) in [(y, 16, 0), (u, 8, 100), (v, 8, 200)] {
            for (n, value) in plane.iter_mut().enumerate() {
                *value = start + (n / stride * 10 + n % stride) as u8;
            }
        }
        let mut out = [0; 6 * 4 * 3 / 2];
        to_nv12(&picture, &mut out);
        let expected = [
            [0, 1, 2, 3, 4, 5],
            [10, 11, 12, 13, 14, 15],
            [20, 21, 22, 23, 24, 25],
            [30, 31, 32, 33, 34, 35],
            [100, 200, 101, 201, 102, 202],
            [110, 210, 111, 211, 112, 212],
        ];
        assert_eq!(out, *expected.as_flattened());
    }
}
