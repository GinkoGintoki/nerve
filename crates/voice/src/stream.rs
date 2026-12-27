//! Sharing a screen: what is shared ([`ScreenSource`], [`SoundSource`]), how
//! well ([`Quality`]), and what viewers get ([`Picture`]).
//!
//! Sources run on their own threads and hand frames to a sink; the connection
//! encodes and sends them.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use futures_util::FutureExt;
use libwebrtc::audio_frame::AudioFrame;
use libwebrtc::audio_source::native::NativeAudioSource;
use libwebrtc::native::yuv_helper;
use libwebrtc::video_frame::{FrameMetadata, I420Buffer, VideoBuffer, VideoFrame, VideoRotation};
use libwebrtc::video_source::native::NativeVideoSource;

use tokio::sync::mpsc::UnboundedSender;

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

/// Whether anybody watches what is shared. While nobody does, nothing is
/// captured, encoded or sent. Assumed until the server says otherwise: older
/// ones never say.
#[derive(Clone)]
pub(crate) struct Audience(Arc<AtomicBool>);

impl Audience {
    pub fn new() -> Self {
        Self(Arc::new(AtomicBool::new(true)))
    }

    pub fn is_there(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    pub fn set(&self, there: bool) {
        self.0.store(there, Ordering::Relaxed);
    }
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
    audience: Audience,
    /// The first picture is through. It always goes: opening the encoder
    /// takes a moment, which the first viewer then doesn't wait for.
    ready: Arc<AtomicBool>,
    max_height: u32,
    started: Instant,
    updates: UnboundedSender<Update>,
}

impl FrameSink {
    pub(crate) fn new(
        way: Arc<Mutex<Way>>,
        audience: Audience,
        quality: Quality,
        updates: UnboundedSender<Update>,
    ) -> Self {
        Self {
            way,
            audience,
            ready: Arc::default(),
            max_height: quality.max_height,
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
        self.audience.is_there() || !self.ready.load(Ordering::Relaxed)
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
        source.capture_frame(&VideoFrame {
            rotation: VideoRotation::VideoRotation0,
            timestamp_us: time_us,
            // Travels with the frame, so viewers can measure the delay.
            frame_metadata: Some(FrameMetadata {
                user_timestamp: Some(wall_clock_us()),
                frame_id: None,
                user_data: None,
            }),
            buffer: picture,
        });
    }
}

/// Takes captured sound to the encoder: stereo, 48 kHz.
#[derive(Clone)]
pub struct SoundSink {
    source: NativeAudioSource,
    audience: Audience,
}

impl SoundSink {
    pub(crate) fn new(source: NativeAudioSource, audience: Audience) -> Self {
        Self { source, audience }
    }

    /// 10 ms of sound: 480 left/right pairs, interleaved.
    pub fn push(&self, stereo: &[i16]) {
        if !self.audience.is_there() {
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
