//! The media pipeline under test, all in one process:
//!
//! source (screen or test pattern) → NativeVideoSource → encoder → sender
//! PeerConnection ⇄ loopback UDP ⇄ receiver PeerConnection → decoder →
//! BGRA frame for the UI. Sound rides the same connection (see `audio`).
//!
//! Every frame carries its capture wall-clock time in a packet trailer, so the
//! receiver can measure true capture → decoded delay.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, anyhow};
use futures_util::{FutureExt, StreamExt};
use gpui::RenderImage;
use libwebrtc::audio_source::AudioSourceOptions;
use libwebrtc::audio_source::native::NativeAudioSource;
use libwebrtc::desktop_capturer::{
    CaptureError, DesktopCaptureSourceType, DesktopCapturer, DesktopCapturerOptions, DesktopFrame,
};
use libwebrtc::native::packet_trailer;
use libwebrtc::native::yuv_helper;
use libwebrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
use libwebrtc::prelude::*;
use libwebrtc::stats::RtcStats;
use libwebrtc::video_frame::FrameMetadata;
use libwebrtc::video_source::native::NativeVideoSource;
use libwebrtc::video_stream::native::NativeVideoStream;
use tokio::sync::{mpsc, watch};

use crate::Args;
use crate::audio::{self, AudioCounters, AudioSource};
use crate::stats::{Sample, SampleWindow};

/// Encode at most this many pixels tall; wider-than-16:9 screens keep their aspect.
const TARGET_HEIGHT: u32 = 1080;

pub fn wall_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

/// What the UI needs: the newest decoded frame and the newest stats.
pub struct Outputs {
    pub frames: watch::Receiver<Option<Arc<RenderImage>>>,
    pub stats: watch::Receiver<Option<Sample>>,
}

/// Counters shared between pipeline threads.
#[derive(Default)]
struct Counters {
    captured: AtomicU64,
    decoded: AtomicU64,
    /// Capture → decoded delays (µs) since the last stats tick.
    delays_us: Mutex<Vec<u64>>,
    source_size: Mutex<(u32, u32)>,
}

pub fn start(args: Args, runtime: &tokio::runtime::Runtime) -> anyhow::Result<Outputs> {
    let (frame_tx, frames) = watch::channel(None);
    let (stats_tx, stats) = watch::channel(None);
    let counters = Arc::new(Counters::default());

    let pipeline = Pipeline {
        args,
        counters,
        audio: Arc::default(),
        frame_tx,
        stats_tx,
    };
    runtime.spawn(async move {
        if let Err(err) = pipeline.run().await {
            eprintln!("media pipeline failed: {err:#}");
            std::process::exit(1);
        }
    });
    Ok(Outputs { frames, stats })
}

struct Pipeline {
    args: Args,
    counters: Arc<Counters>,
    audio: Arc<AudioCounters>,
    frame_tx: watch::Sender<Option<Arc<RenderImage>>>,
    stats_tx: watch::Sender<Option<Sample>>,
}

impl Pipeline {
    async fn run(self) -> anyhow::Result<()> {
        // Deliver decoded frames immediately instead of smoothing playout;
        // watching a live stream, lower delay beats perfectly even pacing.
        let factory = if self.args.smooth_playout {
            PeerConnectionFactory::default()
        } else {
            PeerConnectionFactory::with_zero_playout_delay()
        };
        let config = RtcConfiguration::default();
        let send_pc = factory
            .create_peer_connection(config.clone())
            .map_err(|e| anyhow!("sender pc: {e:?}"))?;
        let recv_pc = factory
            .create_peer_connection(config)
            .map_err(|e| anyhow!("receiver pc: {e:?}"))?;

        // Resolution is only known once the first screen frame arrives, but
        // NativeVideoSource adapts to whatever frames it gets; this is a hint.
        let source = NativeVideoSource::new(
            VideoResolution {
                width: 1920,
                height: TARGET_HEIGHT,
            },
            true,
        );
        let track = factory.create_video_track("screen", source.clone());

        let bitrate = (self.args.bitrate_mbps * 1_000_000.0) as u64;
        let transceiver = send_pc
            .add_transceiver(
                MediaStreamTrack::Video(track),
                RtpTransceiverInit {
                    direction: RtpTransceiverDirection::SendOnly,
                    stream_ids: vec!["screen".into()],
                    send_encodings: vec![RtpEncodingParameters {
                        max_bitrate: Some(bitrate),
                        max_framerate: Some(self.args.fps as f64),
                        ..Default::default()
                    }],
                },
            )
            .map_err(|e| anyhow!("add transceiver: {e:?}"))?;

        let wanted = format!("video/{}", self.args.codec.mime());
        let codecs: Vec<_> = factory
            .get_rtp_sender_capabilities(MediaType::Video)
            .codecs
            .into_iter()
            .filter(|c| {
                c.mime_type.eq_ignore_ascii_case(&wanted)
                    || ["video/rtx", "video/red", "video/ulpfec"]
                        .iter()
                        .any(|m| c.mime_type.eq_ignore_ascii_case(m))
            })
            .collect();
        if !codecs
            .iter()
            .any(|c| c.mime_type.eq_ignore_ascii_case(&wanted))
        {
            anyhow::bail!("codec {wanted} isn't available in this libwebrtc build");
        }
        transceiver
            .set_codec_preferences(codecs)
            .map_err(|e| anyhow!("codec preferences: {e:?}"))?;

        let sender = transceiver.sender();
        sender.set_video_encoder_backend(self.args.encoder.backend());
        let mut params = sender.parameters();
        params.set_degradation_preference(self.args.degradation.preference());
        sender
            .set_parameters(params)
            .map_err(|e| anyhow!("sender parameters: {e:?}"))?;
        send_pc
            .set_bitrate(BitrateSettings {
                // A high floor and start keep the encoder at full resolution
                // instead of starting small and never scaling back up.
                min_bitrate_bps: Some((self.args.min_bitrate_mbps * 1e6) as u64),
                start_bitrate_bps: Some(bitrate),
                max_bitrate_bps: Some(bitrate),
            })
            .map_err(|e| anyhow!("bitrate: {e:?}"))?;

        // Sound: stereo Opus at music quality, no voice processing (echo
        // cancellation or noise suppression would mangle music and games).
        let audio_kind = self.args.audio_source();
        let audio_kbps = self.args.audio_kbps;
        let audio_source = if audio_kind == AudioSource::Off {
            None
        } else {
            let source = NativeAudioSource::new(
                AudioSourceOptions::default(),
                audio::RATE,
                audio::CHANNELS,
                0,
            );
            let track = factory.create_audio_track("sound", source.clone());
            send_pc
                .add_transceiver(
                    MediaStreamTrack::Audio(track),
                    RtpTransceiverInit {
                        direction: RtpTransceiverDirection::SendOnly,
                        stream_ids: vec!["screen".into()],
                        send_encodings: vec![RtpEncodingParameters {
                            max_bitrate: Some(audio_kbps as u64 * 1000),
                            ..Default::default()
                        }],
                    },
                )
                .map_err(|e| anyhow!("add audio transceiver: {e:?}"))?;
            Some(source)
        };
        let music = |sdp: SessionDescription| {
            SessionDescription::parse(
                &audio::opus_music_sdp(&sdp.to_string(), audio_kbps),
                sdp.sdp_type(),
            )
            .map_err(|e| anyhow!("munged sdp: {e:?}"))
        };

        // Capture timestamps travel inside each encoded frame.
        let trailer = packet_trailer::create_sender_handler(&factory, &sender);
        trailer.set_enabled(true);
        source.set_packet_trailer_handler(trailer);

        let (track_tx, mut track_rx) = mpsc::unbounded_channel();
        recv_pc.on_track(Some(Box::new(move |event| {
            let _ = track_tx.send(event);
        })));

        // Trickle ICE between the two in-process peers. Candidates queue up in
        // the channels until both descriptions are set.
        let (send_ice_tx, mut send_ice_rx) = mpsc::unbounded_channel::<IceCandidate>();
        let (recv_ice_tx, mut recv_ice_rx) = mpsc::unbounded_channel::<IceCandidate>();
        send_pc.on_ice_candidate(Some(Box::new(move |c| {
            let _ = send_ice_tx.send(c);
        })));
        recv_pc.on_ice_candidate(Some(Box::new(move |c| {
            let _ = recv_ice_tx.send(c);
        })));

        let offer = send_pc
            .create_offer(OfferOptions::default())
            .await
            .map_err(|e| anyhow!("offer: {e:?}"))?;
        let offer = music(offer)?;
        send_pc
            .set_local_description(offer.clone())
            .await
            .map_err(|e| anyhow!("set local offer: {e:?}"))?;
        recv_pc
            .set_remote_description(offer)
            .await
            .map_err(|e| anyhow!("set remote offer: {e:?}"))?;
        let answer = recv_pc
            .create_answer(AnswerOptions::default())
            .await
            .map_err(|e| anyhow!("answer: {e:?}"))?;
        let answer = music(answer)?;
        recv_pc
            .set_local_description(answer.clone())
            .await
            .map_err(|e| anyhow!("set local answer: {e:?}"))?;
        send_pc
            .set_remote_description(answer)
            .await
            .map_err(|e| anyhow!("set remote answer: {e:?}"))?;

        let (pc_a, pc_b) = (send_pc.clone(), recv_pc.clone());
        tokio::spawn(async move {
            while let Some(c) = send_ice_rx.recv().await {
                let _ = pc_b.add_ice_candidate(c).await;
            }
        });
        tokio::spawn(async move {
            while let Some(c) = recv_ice_rx.recv().await {
                let _ = pc_a.add_ice_candidate(c).await;
            }
        });

        // Start producing frames.
        let counters = self.counters.clone();
        let args = self.args.clone();
        std::thread::Builder::new()
            .name("capture".into())
            .spawn(move || match args.source {
                crate::Source::Pattern => pattern_loop(source, args.fps, counters),
                crate::Source::Screen => screen_loop(source, &args, counters),
            })?;

        if let Some(source) = audio_source.clone() {
            let blocks = audio::start_source(audio_kind, self.audio.clone())?;
            tokio::spawn(audio::feed(
                source,
                blocks,
                self.audio.clone(),
                audio_kind == AudioSource::System,
            ));
        }
        let speaker = match (self.args.play, &audio_source) {
            (true, Some(_)) => match audio::open_speaker() {
                Ok(speaker) => Some(speaker),
                Err(err) => {
                    eprintln!("can't play sound: {err:#}");
                    None
                }
            },
            _ => None,
        };

        // Receive and decode.
        let (mut got_video, mut got_audio) = (false, audio_source.is_none());
        while !(got_video && got_audio) {
            let event = tokio::time::timeout(Duration::from_secs(10), track_rx.recv())
                .await
                .context("remote tracks missing after 10 s (connection failed?)")?
                .context("track channel closed")?;
            match event.track {
                MediaStreamTrack::Video(remote) => {
                    let receive_trailer =
                        packet_trailer::create_receiver_handler(&factory, &event.receiver);
                    receive_trailer.set_enabled(true);
                    remote.set_packet_trailer_handler(receive_trailer);
                    let stream = NativeVideoStream::new(remote);
                    tokio::spawn(receive_loop(
                        stream,
                        self.counters.clone(),
                        self.frame_tx.clone(),
                    ));
                    got_video = true;
                }
                MediaStreamTrack::Audio(remote) => {
                    tokio::spawn(audio::receive(remote, self.audio.clone(), speaker.clone()));
                    got_audio = true;
                }
            }
        }

        stats_loop(
            send_pc,
            recv_pc,
            self.counters,
            self.audio,
            self.stats_tx,
            self.args.clone(),
        )
        .await;
        Ok(())
    }
}

fn frame_with_timestamp<T: AsRef<dyn VideoBuffer>>(buffer: T, start: Instant) -> VideoFrame<T> {
    VideoFrame {
        rotation: VideoRotation::VideoRotation0,
        timestamp_us: start.elapsed().as_micros() as i64,
        frame_metadata: Some(FrameMetadata {
            user_timestamp: Some(wall_us()),
            frame_id: None,
            user_data: None,
        }),
        buffer,
    }
}

/// Synthetic 1080p content shaped like a game: a detailed static "world" that
/// the camera pans across (encoders handle that with motion vectors), a moving
/// box, and a small patch of fresh noise (particles/grain) every frame.
fn pattern_loop(source: NativeVideoSource, fps: u32, counters: Arc<Counters>) {
    const W: u32 = 1920;
    const H: u32 = 1080;
    const WORLD_W: u32 = 4096;
    *counters.source_size.lock().unwrap() = (W, H);

    let hash = |x: u32, y: u32| {
        let mut h = x.wrapping_mul(0x9E37_79B1) ^ y.wrapping_mul(0x85EB_CA77);
        h ^= h >> 15;
        h = h.wrapping_mul(0xC2B2_AE3D);
        (h ^ (h >> 13)) as u8
    };
    // Detail at several scales, like terrain and buildings.
    let world: Vec<u8> = (0..H)
        .flat_map(|y| (0..WORLD_W).map(move |x| (x, y)))
        .map(|(x, y)| {
            let coarse = hash(x / 64, y / 64) as u32;
            let mid = hash(x / 8, y / 8) as u32;
            let fine = hash(x, y) as u32;
            ((coarse * 5 + mid * 2 + fine) / 8 * 219 / 255 + 16) as u8
        })
        .collect();

    let start = Instant::now();
    let interval = Duration::from_secs_f64(1.0 / fps as f64);
    let mut seed: u32 = 0x1234_5678;
    for n in 0u64.. {
        let mut buffer = I420Buffer::new(W, H);
        let (stride_y, _, _) = buffer.strides();
        let (y, u, v) = buffer.data_mut();
        let pan = (n * 6 % WORLD_W as u64) as usize;
        let (bx, by) = (
            (n * 9 % (W as u64 - 200)) as u32,
            (n * 5 % (H as u64 - 200)) as u32,
        );
        for row in 0..H {
            let line = &mut y[(row * stride_y) as usize..][..W as usize];
            let world_row = &world[(row * WORLD_W) as usize..][..WORLD_W as usize];
            let first = (WORLD_W as usize - pan).min(W as usize);
            line[..first].copy_from_slice(&world_row[pan..pan + first]);
            line[first..].copy_from_slice(&world_row[..W as usize - first]);
            if (by..by + 200).contains(&row) {
                line[bx as usize..bx as usize + 200].fill(235);
            }
            if row < 90 {
                for px in &mut line[..160] {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    *px = (seed & 0xff) as u8;
                }
            }
        }
        u.fill(((n / 2) % 200 + 28) as u8);
        v.fill(128);

        source.capture_frame(&frame_with_timestamp(buffer, start));
        counters.captured.fetch_add(1, Ordering::Relaxed);

        let next = start + interval * (n as u32 + 1);
        if let Some(wait) = next.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
    }
}

/// Capture the screen, convert to I420, scale to 1080p, feed the encoder.
fn screen_loop(source: NativeVideoSource, args: &Args, counters: Arc<Counters>) {
    let start = Instant::now();
    let callback = {
        let counters = counters.clone();
        let mut full = I420Buffer::new(2, 2);
        move |result: Result<DesktopFrame, CaptureError>| {
            let frame = match result {
                Ok(frame) => frame,
                Err(CaptureError::Temporary) => return,
                Err(CaptureError::Permanent) => {
                    eprintln!(
                        "screen capture failed permanently (Screen Recording permission missing?)"
                    );
                    std::process::exit(2);
                }
            };
            let (w, h) = (frame.width() as u32 & !1, frame.height() as u32 & !1);
            if w == 0 || h == 0 {
                return;
            }
            *counters.source_size.lock().unwrap() = (w, h);
            if full.width() != w || full.height() != h {
                full = I420Buffer::new(w, h);
            }
            let (sy, su, sv) = full.strides();
            let (y, u, v) = full.data_mut();
            yuv_helper::argb_to_i420(
                frame.data(),
                frame.stride(),
                y,
                sy,
                u,
                su,
                v,
                sv,
                w as i32,
                h as i32,
            );
            let buffer = if h > TARGET_HEIGHT {
                let out_w = ((w as u64 * TARGET_HEIGHT as u64 / h as u64) as i32) & !1;
                full.scale(out_w, TARGET_HEIGHT as i32)
            } else {
                full.scale(w as i32, h as i32)
            };
            source.capture_frame(&frame_with_timestamp(buffer, start));
            counters.captured.fetch_add(1, Ordering::Relaxed);
        }
    };

    let mut options = DesktopCapturerOptions::new(DesktopCaptureSourceType::Screen);
    options.set_include_cursor(true);
    #[cfg(target_os = "macos")]
    options.set_sck_system_picker(args.picker);
    let Some(mut capturer) = DesktopCapturer::new(options) else {
        eprintln!("couldn't create a screen capturer");
        std::process::exit(2);
    };
    let first = capturer.get_source_list().into_iter().next();
    if let Some(source) = &first {
        println!("capturing screen: {:?}", source.title());
    }
    capturer.start_capture(first, callback);

    let interval = Duration::from_secs_f64(1.0 / args.fps as f64);
    let started = Instant::now();
    for n in 1u32.. {
        capturer.capture_frame();
        let next = started + interval * n;
        if let Some(wait) = next.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
    }
}

/// Pull decoded frames, keep only the newest, convert to BGRA for GPUI.
async fn receive_loop(
    mut stream: NativeVideoStream,
    counters: Arc<Counters>,
    frame_tx: watch::Sender<Option<Arc<RenderImage>>>,
) {
    while let Some(mut frame) = stream.next().await {
        record_delay(&counters, &frame);
        // Skip ahead if the UI side fell behind; never queue stale video.
        while let Some(Some(newer)) = stream.next().now_or_never() {
            record_delay(&counters, &newer);
            frame = newer;
        }
        let (w, h) = (frame.buffer.width(), frame.buffer.height());
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        // libyuv "ARGB" is B,G,R,A in memory, which is what GPUI wants.
        frame
            .buffer
            .to_argb(VideoFormatType::ARGB, &mut bgra, w * 4, w as i32, h as i32);
        let Some(image) = image::RgbaImage::from_raw(w, h, bgra) else {
            continue;
        };
        let render = RenderImage::new(vec![image::Frame::new(image)]);
        let _ = frame_tx.send(Some(Arc::new(render)));
    }
}

fn record_delay(counters: &Counters, frame: &BoxVideoFrame) {
    counters.decoded.fetch_add(1, Ordering::Relaxed);
    if let Some(sent) = frame.frame_metadata.as_ref().and_then(|m| m.user_timestamp) {
        let now = wall_us();
        if now >= sent {
            counters.delays_us.lock().unwrap().push(now - sent);
        }
    }
}

/// Once a second: WebRTC stats from both peers plus process CPU and memory.
async fn stats_loop(
    send_pc: PeerConnection,
    recv_pc: PeerConnection,
    counters: Arc<Counters>,
    audio: Arc<AudioCounters>,
    stats_tx: watch::Sender<Option<Sample>>,
    args: Args,
) {
    let pid = sysinfo::Pid::from_u32(std::process::id());
    let mut system = sysinfo::System::new();
    let kind = sysinfo::ProcessRefreshKind::nothing()
        .with_cpu()
        .with_memory();
    let mut window = SampleWindow::default();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let started = Instant::now();
    tick.tick().await;

    loop {
        tick.tick().await;
        let mut sample = Sample {
            second: started.elapsed().as_secs(),
            ..Default::default()
        };

        if let Ok(stats) = send_pc.get_stats().await {
            let mut codec_ids = Vec::new();
            let mut audio_codec_id = None;
            for s in &stats {
                if let RtcStats::OutboundRtp(o) = s
                    && o.stream.kind == "audio"
                {
                    sample.audio_bytes_sent = o.sent.bytes_sent;
                    audio_codec_id = Some(o.stream.codec_id.clone());
                }
                if let RtcStats::OutboundRtp(o) = s
                    && o.stream.kind == "video"
                {
                    sample.encode_fps = o.outbound.frames_per_second;
                    sample.encoded_size = (o.outbound.frame_width, o.outbound.frame_height);
                    sample.encoder = o.outbound.encoder_implementation.clone();
                    sample.limitation = format!("{:?}", o.outbound.quality_limitation_reason);
                    sample.bytes_sent = o.sent.bytes_sent;
                    if o.outbound.frames_encoded > 0 {
                        sample.encode_ms_avg = o.outbound.total_encode_time * 1000.0
                            / o.outbound.frames_encoded as f64;
                    }
                    codec_ids.push(o.stream.codec_id.clone());
                }
            }
            for s in &stats {
                if let RtcStats::Codec(c) = s
                    && codec_ids.contains(&c.rtc.id)
                {
                    sample.codec = c.codec.mime_type.clone();
                }
                if let RtcStats::Codec(c) = s
                    && audio_codec_id.as_ref() == Some(&c.rtc.id)
                {
                    sample.audio_codec = format!(
                        "{} {}ch",
                        c.codec.mime_type.trim_start_matches("audio/"),
                        c.codec.channels
                    );
                }
            }
        }
        if let Ok(stats) = recv_pc.get_stats().await {
            for s in &stats {
                if let RtcStats::InboundRtp(i) = s
                    && i.stream.kind == "audio"
                {
                    sample.audio_samples_total = i.inbound.total_samples_received;
                    sample.audio_concealed_total = i.inbound.concealed_samples;
                    sample.audio_jitter_delay_total = i.inbound.jitter_buffer_delay;
                    sample.audio_jitter_count_total = i.inbound.jitter_buffer_emitted_count;
                    sample.audio_packets_lost = i.received.packets_lost;
                }
                if let RtcStats::InboundRtp(i) = s
                    && i.stream.kind == "video"
                {
                    sample.decode_fps = i.inbound.frames_per_second;
                    sample.decoder = i.inbound.decoder_implementation.clone();
                    sample.packets_lost = i.received.packets_lost;
                    if i.inbound.frames_decoded > 0 {
                        sample.decode_ms_avg =
                            i.inbound.total_decode_time * 1000.0 / i.inbound.frames_decoded as f64;
                    }
                }
            }
        }

        system.refresh_processes_specifics(sysinfo::ProcessesToUpdate::Some(&[pid]), true, kind);
        if let Some(process) = system.process(pid) {
            sample.cpu_percent = process.cpu_usage();
            sample.rss_mb = process.memory() as f64 / (1024.0 * 1024.0);
        }

        sample.source_size = *counters.source_size.lock().unwrap();
        sample.captured = counters.captured.swap(0, Ordering::Relaxed);
        sample.decoded = counters.decoded.swap(0, Ordering::Relaxed);
        let delays = std::mem::take(&mut *counters.delays_us.lock().unwrap());
        sample.set_delays(delays);
        sample.audio_frames_sent = audio.frames_sent.swap(0, Ordering::Relaxed);
        sample.audio_frames_received = audio.frames_received.swap(0, Ordering::Relaxed);
        sample.audio_send_peak = audio.send_peak.swap(0, Ordering::Relaxed);
        sample.audio_receive_peak = audio.receive_peak.swap(0, Ordering::Relaxed);
        let audio_delays = std::mem::take(&mut *audio.delays_us.lock().unwrap());
        sample.set_audio_delays(audio_delays);
        window.push(&mut sample);

        println!("{}", sample.line());
        let _ = stats_tx.send(Some(sample));

        if args
            .seconds
            .is_some_and(|limit| started.elapsed().as_secs() >= limit)
        {
            println!("{}", window.summary(&args));
            std::process::exit(0);
        }
    }
}
