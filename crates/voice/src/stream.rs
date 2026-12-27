//! Sharing a screen: what is shared ([`ScreenSource`], [`SoundSource`]), how
//! well ([`Quality`]), and what viewers get ([`Picture`]).
//!
//! Sources run on their own threads and hand frames to a sink; the connection
//! encodes and sends them.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use libwebrtc::audio_frame::AudioFrame;
use libwebrtc::audio_source::native::NativeAudioSource;
use libwebrtc::native::yuv_helper;
use libwebrtc::video_frame::{FrameMetadata, I420Buffer, VideoBuffer, VideoFrame, VideoRotation};
use libwebrtc::video_source::native::NativeVideoSource;

use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::watch;

use crate::encoder::{Encoders, Own};
use crate::{RATE, Update};

/// How a screen is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quality {
    /// Pictures are scaled down to at most this height, keeping their shape.
    pub max_height: u32,
    pub fps: u32,
    /// The most the picture may use, in bits per second; less when the
    /// network can't take it.
    pub max_bitrate: u64,
}

impl Quality {
    pub const HD_30: Quality = Quality {
        max_height: 720,
        fps: 30,
        max_bitrate: 2_500_000,
    };
    pub const FULL_HD_60: Quality = Quality {
        max_height: 1080,
        fps: 60,
        max_bitrate: 6_000_000,
    };
    /// 1440p: 1.8 times the pixels of [`Quality::FULL_HD_60`].
    pub const QUAD_HD_60: Quality = Quality {
        max_height: 1440,
        fps: 60,
        max_bitrate: 10_000_000,
    };
    /// For computers whose processor has to encode: few manage 1440p at 60.
    pub const QUAD_HD_30: Quality = Quality {
        max_height: 1440,
        fps: 30,
        max_bitrate: 7_000_000,
    };
}

/// A screen, window or test pattern. Started when sharing begins, stopped
/// when the returned guard is dropped.
pub trait ScreenSource: Send {
    fn start(self: Box<Self>, sink: FrameSink) -> anyhow::Result<Box<dyn Send>>;
}

/// The computer's sound (or a test tone), the same way.
pub trait SoundSource: Send {
    fn start(self: Box<Self>, sink: SoundSink) -> anyhow::Result<Box<dyn Send>>;
}

/// What to share.
pub struct Share {
    pub screen: Box<dyn ScreenSource>,
    pub sound: Option<Box<dyn SoundSource>>,
    pub quality: Quality,
    /// For tests: encode with this instead of the best that this computer has.
    pub encoders: Option<Arc<dyn Encoders>>,
}

/// How the shared screen goes out at the moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sending {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// The graphics card encodes, not the processor.
    pub on_graphics_card: bool,
}

/// Whether what is shared goes out. While nobody watches it doesn't: then
/// there's no need to capture or encode anything either. A connection has one
/// for everything it ever shares.
#[derive(Clone)]
pub(crate) struct Outlet {
    stage: Arc<watch::Sender<Stage>>,
    /// When WebRTC got its first picture.
    first: Arc<OnceLock<Instant>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    /// Nobody watches.
    Closed,
    /// Somebody wants to: pictures are captured, but none is encoded yet.
    Opening,
    /// WebRTC has one of them to start with.
    Ready,
    Open,
}

impl Default for Outlet {
    fn default() -> Self {
        Self {
            stage: Arc::new(watch::Sender::new(Stage::Closed)),
            first: Arc::default(),
        }
    }
}

impl Outlet {
    pub fn is_wanted(&self) -> bool {
        *self.stage.borrow() != Stage::Closed
    }

    pub fn set(&self, stage: Stage) {
        self.stage.send_replace(stage);
    }

    /// Waits for a picture to start with.
    pub async fn ready(&self) {
        let mut stage = self.stage.subscribe();
        // Can't fail: the sender is right here.
        let _ = stage.wait_for(|s| *s == Stage::Ready).await;
    }
}

/// WebRTC tells its encoder how many pictures a second to expect: the average
/// of this long. After a while without a viewer that's next to none, and the
/// encoder makes the first pictures many times too big.
const AVERAGED_OVER: Duration = Duration::from_secs(3);

/// How often to hand WebRTC the picture it starts with, so that it expects
/// `fps`. It counts them all, but encodes only the last one. `running` is how
/// long ago it got the first picture ever.
fn copies(fps: u32, running: Duration) -> u32 {
    let counted = running.min(AVERAGED_OVER).as_secs_f64();
    // Not all that belong there, or it would expect too many a moment later,
    // when the real ones have been added.
    (fps as f64 * counted * 2.0 / 3.0) as u32
}

/// Who encodes the captured pictures.
pub(crate) enum Way {
    WebRtc(NativeVideoSource),
    Own(Own),
    /// Changing from one to the other, or not sharing: pictures are dropped.
    Closed,
}

/// Takes captured pictures to the encoder.
#[derive(Clone)]
pub struct FrameSink {
    way: Arc<Mutex<Way>>,
    outlet: Outlet,
    /// The first picture is through. It always goes as far as the encoder:
    /// opening our own takes a moment, which no viewer then waits for, and
    /// libwebrtc makes up black pictures until it's given one.
    ready: Arc<AtomicBool>,
    max_height: u32,
    fps: u32,
    started: Instant,
    updates: UnboundedSender<Update>,
}

impl FrameSink {
    pub(crate) fn new(
        way: Arc<Mutex<Way>>,
        outlet: Outlet,
        quality: Quality,
        updates: UnboundedSender<Update>,
    ) -> Self {
        Self {
            way,
            outlet,
            ready: Arc::default(),
            max_height: quality.max_height,
            fps: quality.fps,
            started: Instant::now(),
            updates,
        }
    }

    /// The screen can't be captured any more (a closed window, a cancelled
    /// picker): sharing ends, and `why` is shown.
    pub fn ended(&self, why: &str) {
        let _ = self.updates.send(Update::ShareEnded(why.to_owned()));
    }

    /// Whether pictures are of any use now. Those pushed anyway are dropped.
    pub fn wants_pictures(&self) -> bool {
        self.outlet.is_wanted() || !self.ready.load(Ordering::Relaxed)
    }

    /// A captured picture, 4 bytes per pixel in B, G, R, A order (what
    /// screen capture gives on every system).
    pub fn push_bgra(&self, data: &[u8], stride: u32, width: u32, height: u32) {
        let (width, height) = (width & !1, height & !1);
        if width == 0 || height == 0 || !self.wants_pictures() {
            return;
        }
        let mut full = I420Buffer::new(width, height);
        let (sy, su, sv) = full.strides();
        let (y, u, v) = full.data_mut();
        // libyuv's "ARGB" is B, G, R, A in memory.
        yuv_helper::argb_to_i420(
            data,
            stride,
            y,
            sy,
            u,
            su,
            v,
            sv,
            width as i32,
            height as i32,
        );
        self.push_i420(full);
    }

    /// A picture already in the encoder's format.
    pub fn push_i420(&self, mut picture: I420Buffer) {
        if !self.wants_pictures() {
            return;
        }
        let (width, height) = (picture.width(), picture.height());
        let picture = if height > self.max_height {
            let scaled_width = (width as u64 * self.max_height as u64 / height as u64) as i32 & !1;
            picture.scale(scaled_width, self.max_height as i32)
        } else {
            picture
        };
        let time_us = self.started.elapsed().as_micros() as i64;
        self.ready.store(true, Ordering::Relaxed);
        let source = match &mut *self.way.lock().unwrap() {
            Way::WebRtc(source) => source.clone(),
            Way::Own(encoder) => return encoder.push(picture, time_us),
            Way::Closed => return,
        };
        let mut frame = VideoFrame {
            rotation: VideoRotation::VideoRotation0,
            timestamp_us: time_us,
            // Travels with the frame, so viewers can measure the delay.
            frame_metadata: Some(FrameMetadata {
                user_timestamp: Some(wall_clock_us()),
                frame_id: None,
                user_data: None,
            }),
            buffer: picture,
        };
        source.capture_frame(&frame);
        let first = *self.outlet.first.get_or_init(Instant::now);
        if *self.outlet.stage.borrow() != Stage::Opening {
            return;
        }
        for _ in 0..copies(self.fps, first.elapsed()) {
            // WebRTC's clock for pictures counts milliseconds.
            std::thread::sleep(Duration::from_millis(1));
            frame.timestamp_us = self.started.elapsed().as_micros() as i64;
            source.capture_frame(&frame);
        }
        self.outlet.stage.send_if_modified(|stage| {
            let opening = *stage == Stage::Opening;
            if opening {
                *stage = Stage::Ready;
            }
            opening
        });
    }
}

/// Takes captured sound to the encoder: stereo, 48 kHz.
#[derive(Clone)]
pub struct SoundSink {
    source: NativeAudioSource,
    outlet: Outlet,
}

impl SoundSink {
    pub(crate) fn new(source: NativeAudioSource, outlet: Outlet) -> Self {
        Self { source, outlet }
    }

    /// 10 ms of sound: 480 left/right pairs, interleaved.
    pub fn push(&self, stereo: &[i16]) {
        if !self.outlet.is_wanted() {
            return;
        }
        let frame = AudioFrame {
            data: stereo.into(),
            sample_rate: RATE,
            num_channels: 2,
            samples_per_channel: (stereo.len() / 2) as u32,
        };
        // Without a queue this finishes immediately.
        if let Some(Err(err)) = self.source.capture_frame(&frame).now_or_never() {
            log::debug!("screen sound frame: {err:?}");
        }
    }
}

/// One decoded picture of the stream being watched.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    /// 4 bytes per pixel, B, G, R, A, rows without gaps; see [`Picture::take`].
    bgra: Mutex<Vec<u8>>,
    /// Microseconds from capture on the streamer's computer to here, if its
    /// clock and ours agree (they do in tests on one computer).
    pub delay_us: Option<u64>,
}

impl Picture {
    pub(crate) fn new(width: u32, height: u32, bgra: Vec<u8>, delay_us: Option<u64>) -> Self {
        Self {
            width,
            height,
            bgra: bgra.into(),
            delay_us,
        }
    }

    /// The pixels, taken out without copying (a 1080p picture is 8 MB, 60
    /// times a second); empty for anyone taking them later.
    pub fn take(&self) -> Vec<u8> {
        std::mem::take(&mut *self.bgra.lock().unwrap())
    }
}

/// The newest picture, or `None` when nothing is being watched.
pub type Pictures = tokio::sync::watch::Receiver<Option<Arc<Picture>>>;

pub(crate) fn wall_clock_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webrtc_expects_about_as_many_pictures_as_will_come() {
        let long = Duration::from_secs(600);
        for fps in [30, 60] {
            let given = copies(fps, long);
            // What it expects at the start, and once the real ones have
            // filled the rest of what it averages.
            let (from, to) = (given / 3, (given + fps * 3) / 3);
            assert!(from * 3 >= fps * 2 - 3, "{fps} fps: only {from} expected");
            assert!(to <= fps * 5 / 3, "{fps} fps: {to} expected");
        }
        // It averages over less when it hasn't been running for that long.
        assert_eq!(copies(30, Duration::ZERO), 0);
        assert_eq!(copies(30, Duration::from_millis(1500)), 30);
    }
}
