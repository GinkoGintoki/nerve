//! The audio half of the test: system sound (or a beeping test tone) →
//! NativeAudioSource → Opus stereo → receiver → measurements, and optionally
//! out of the speakers.
//!
//! System sound on macOS comes from ScreenCaptureKit with "exclude this
//! process" on, so anything the app itself plays (friends' voices, the
//! `--play` output) is never sent back out. That's what keeps calls free of
//! echo loops.
//!
//! Delay is measured with the test tone: a short beep every 500 ms. The
//! sender notes when each beep starts; the receiver detects each beep's onset
//! in the decoded audio and pairs the two.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use libwebrtc::audio_frame::AudioFrame;
use libwebrtc::audio_source::native::NativeAudioSource;
use libwebrtc::audio_stream::native::NativeAudioStream;
use libwebrtc::prelude::RtcAudioTrack;
use tokio::sync::mpsc;

use crate::media::wall_us;

pub const RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;
/// Samples per channel in one 10 ms frame, the unit WebRTC works in.
pub const FRAME: usize = (RATE / 100) as usize;

const BEEP_EVERY_MS: u64 = 500;
const BEEP_LEN_MS: u64 = 60;
/// Peaks below this count as silence, above `ONSET_LEVEL` as a beep.
const QUIET_LEVEL: u16 = 1_000;
const ONSET_LEVEL: u16 = 4_000;

/// Counters shared between the audio threads and the stats loop.
#[derive(Default)]
pub struct AudioCounters {
    pub frames_sent: AtomicU64,
    pub frames_received: AtomicU64,
    /// Highest absolute sample since the last stats tick.
    pub send_peak: AtomicU32,
    pub receive_peak: AtomicU32,
    /// Wall-clock µs at which each test-tone beep started.
    beeps_sent: Mutex<VecDeque<u64>>,
    /// Beep start → beep heard delays (µs) since the last stats tick.
    pub delays_us: Mutex<Vec<u64>>,
}

pub fn peak(samples: &[i16]) -> u16 {
    samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0)
}

/// Peak level in dBFS (0 = full scale), or None for digital silence.
pub fn dbfs(peak: u32) -> Option<f64> {
    (peak > 0).then(|| 20.0 * (peak as f64 / 32_768.0).log10())
}

fn to_i16(x: f32) -> i16 {
    (x.clamp(-1.0, 1.0) * 32_767.0) as i16
}

/// Turn one block of captured audio into interleaved stereo i16.
///
/// `buffers` holds either one buffer per channel (planar) or a single
/// interleaved buffer with `channels` channels. Mono is duplicated to both
/// sides; channels beyond the first two are dropped.
pub fn interleave_stereo(buffers: &[Vec<f32>], channels: usize) -> Vec<i16> {
    match buffers {
        [] => Vec::new(),
        [one] if channels >= 2 => one
            .chunks_exact(channels)
            .flat_map(|frame| [to_i16(frame[0]), to_i16(frame[1])])
            .collect(),
        [mono] => mono.iter().flat_map(|&s| [to_i16(s); 2]).collect(),
        [left, right, ..] => left
            .iter()
            .zip(right)
            .flat_map(|(&l, &r)| [to_i16(l), to_i16(r)])
            .collect(),
    }
}

/// Where the sent sound comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum AudioSource {
    /// System sound for `--source screen`, the test tone for `--source pattern`.
    Auto,
    /// Everything the computer plays, except this app (macOS 13+).
    System,
    /// A 1 kHz beep every 500 ms; measures delay.
    Tone,
    Off,
}

/// Start producing audio. Blocks of interleaved stereo i16 of any length go
/// into the returned channel.
pub fn start_source(
    kind: AudioSource,
    counters: Arc<AudioCounters>,
) -> anyhow::Result<mpsc::UnboundedReceiver<Vec<i16>>> {
    let (tx, rx) = mpsc::unbounded_channel();
    match kind {
        AudioSource::Tone => {
            std::thread::Builder::new()
                .name("tone".into())
                .spawn(move || tone_loop(tx, counters))?;
        }
        AudioSource::System => system::start(tx)?,
        AudioSource::Auto | AudioSource::Off => unreachable!("resolved by the caller"),
    }
    Ok(rx)
}

fn tone_loop(tx: mpsc::UnboundedSender<Vec<i16>>, counters: Arc<AudioCounters>) {
    let start = Instant::now();
    let beep_frames = BEEP_LEN_MS / 10;
    let period_frames = BEEP_EVERY_MS / 10;
    let mut phase = 0f32;
    let step = 2.0 * std::f32::consts::PI * 1_000.0 / RATE as f32;
    for n in 0u64.. {
        let in_period = n % period_frames;
        let mut block = vec![0i16; FRAME * CHANNELS as usize];
        if in_period < beep_frames {
            if in_period == 0 {
                counters.beeps_sent.lock().unwrap().push_back(wall_us());
            }
            for frame in block.chunks_exact_mut(2) {
                let s = to_i16(0.5 * phase.sin());
                frame.fill(s);
                phase = (phase + step) % (2.0 * std::f32::consts::PI);
            }
        }
        if tx.send(block).is_err() {
            return;
        }
        let next = start + Duration::from_millis(10 * (n + 1));
        if let Some(wait) = next.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
    }
}

/// Re-chunk captured audio into exact 10 ms frames and hand them to WebRTC.
///
/// With `mark_onsets`, sharp sounds after a quiet moment (a click, a
/// notification) are noted as they're sent, so the receiver can measure the
/// delay of real system sound the same way it does for the test tone.
pub async fn feed(
    source: NativeAudioSource,
    mut blocks: mpsc::UnboundedReceiver<Vec<i16>>,
    counters: Arc<AudioCounters>,
    mark_onsets: bool,
) {
    let mut onsets = OnsetDetector::default();
    let frame_len = FRAME * CHANNELS as usize;
    let mut pending: Vec<i16> = Vec::with_capacity(frame_len * 8);
    while let Some(block) = blocks.recv().await {
        pending.extend_from_slice(&block);
        let mut used = 0;
        while pending.len() - used >= frame_len {
            let samples = &pending[used..used + frame_len];
            let level = peak(samples);
            counters
                .send_peak
                .fetch_max(level as u32, Ordering::Relaxed);
            if onsets.push(level) && mark_onsets {
                counters.beeps_sent.lock().unwrap().push_back(wall_us());
            }
            let frame = AudioFrame {
                data: samples.into(),
                sample_rate: RATE,
                num_channels: CHANNELS,
                samples_per_channel: FRAME as u32,
            };
            if let Err(err) = source.capture_frame(&frame).await {
                eprintln!("audio capture_frame failed: {err:?}");
            }
            counters.frames_sent.fetch_add(1, Ordering::Relaxed);
            used += frame_len;
        }
        pending.drain(..used);
    }
}

/// Finds beep onsets in a stream of 10 ms frames: a loud frame after at
/// least 200 ms of quiet.
#[derive(Default)]
pub struct OnsetDetector {
    quiet_frames: u32,
}

impl OnsetDetector {
    pub fn push(&mut self, peak: u16) -> bool {
        let onset = peak >= ONSET_LEVEL && self.quiet_frames >= 20;
        if peak < QUIET_LEVEL {
            self.quiet_frames += 1;
        } else {
            self.quiet_frames = 0;
        }
        onset
    }
}

/// Pair a beep heard at `now` with the newest beep sent before it.
fn match_beep(sent: &mut VecDeque<u64>, now: u64) -> Option<u64> {
    let mut matched = None;
    while let Some(&t) = sent.front()
        && t <= now
    {
        sent.pop_front();
        matched = Some(t);
    }
    matched
        .map(|t| now - t)
        .filter(|&d| d < BEEP_EVERY_MS * 1000)
}

/// Shared buffer between the receiver and the speaker callback.
pub type Speaker = Arc<Mutex<VecDeque<f32>>>;
/// Keep at most 80 ms queued for the speakers; drop older audio.
const SPEAKER_MAX: usize = 80 * (RATE as usize / 1000) * CHANNELS as usize;

/// Pull decoded audio from the remote track, measure it, optionally play it.
pub async fn receive(track: RtcAudioTrack, counters: Arc<AudioCounters>, speaker: Option<Speaker>) {
    let mut stream = NativeAudioStream::new(track, RATE as i32, CHANNELS as i32);
    let mut onsets = OnsetDetector::default();
    while let Some(frame) = stream.next().await {
        counters.frames_received.fetch_add(1, Ordering::Relaxed);
        let level = peak(&frame.data);
        counters
            .receive_peak
            .fetch_max(level as u32, Ordering::Relaxed);
        if onsets.push(level) {
            let now = wall_us();
            if let Some(delay) = match_beep(&mut counters.beeps_sent.lock().unwrap(), now) {
                counters.delays_us.lock().unwrap().push(delay);
            }
        }
        if let Some(speaker) = &speaker {
            let mut queue = speaker.lock().unwrap();
            queue.extend(frame.data.iter().map(|&s| s as f32 / 32_768.0));
            let excess = queue.len().saturating_sub(SPEAKER_MAX);
            queue.drain(..excess);
        }
    }
}

/// Open the default output device and play whatever lands in the returned
/// buffer. The device lives on its own thread for the life of the process.
pub fn open_speaker() -> anyhow::Result<Speaker> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    let speaker: Speaker = Arc::default();
    let queue = speaker.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("speaker".into())
        .spawn(move || {
            let open = || -> anyhow::Result<cpal::Stream> {
                let device = cpal::default_host()
                    .default_output_device()
                    .ok_or_else(|| anyhow::anyhow!("no output device"))?;
                let config = cpal::StreamConfig {
                    channels: CHANNELS as u16,
                    sample_rate: RATE,
                    buffer_size: cpal::BufferSize::Default,
                };
                let stream = device.build_output_stream::<f32, _, _>(
                    config,
                    move |out, _| {
                        let mut queue = queue.lock().unwrap();
                        for s in out.iter_mut() {
                            *s = queue.pop_front().unwrap_or(0.0);
                        }
                    },
                    |err| eprintln!("speaker error: {err}"),
                    None,
                )?;
                stream.play()?;
                Ok(stream)
            };
            match open() {
                Ok(stream) => {
                    let _ = ready_tx.send(Ok(()));
                    let _keep = stream;
                    loop {
                        std::thread::park();
                    }
                }
                Err(err) => {
                    let _ = ready_tx.send(Err(err));
                }
            }
        })?;
    ready_rx.recv()??;
    Ok(speaker)
}

#[cfg(target_os = "macos")]
mod system {
    use screencapturekit::prelude::*;
    use tokio::sync::mpsc;

    use super::{CHANNELS, RATE, interleave_stereo};

    /// Capture all system sound except this process, via ScreenCaptureKit.
    pub fn start(tx: mpsc::UnboundedSender<Vec<i16>>) -> anyhow::Result<()> {
        let content = SCShareableContent::get().map_err(|e| {
            anyhow::anyhow!(
                "can't list displays ({e}); allow this terminal in System Settings → \
                 Privacy & Security → Screen & System Audio Recording"
            )
        })?;
        let display = content
            .displays()
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("no display"))?;
        let filter = SCContentFilter::create()
            .with_display(&display)
            .with_excluding_windows(&[])
            .build()?;
        // The video side of this stream is unused (libwebrtc captures video),
        // so ask for the smallest, slowest video ScreenCaptureKit allows.
        let config = SCStreamConfiguration::new()
            .with_width(64)
            .with_height(64)
            .with_minimum_frame_interval(&CMTime::new(1, 1))
            .with_captures_audio(true)
            .with_excludes_current_process_audio(true)
            .with_sample_rate(RATE as i32)
            .with_channel_count(CHANNELS as i32);
        let mut stream = SCStream::new(&filter, &config)?;
        stream.add_output_handler(
            move |sample: CMSampleBuffer, _kind: SCStreamOutputType| {
                if let Some(block) = convert(&sample) {
                    let _ = tx.send(block);
                }
            },
            SCStreamOutputType::Audio,
        )?;
        stream.start_capture()?;
        println!("capturing system audio (this app's own sound excluded)");
        // The stream stops when dropped; keep it for the life of the process.
        std::mem::forget(stream);
        Ok(())
    }

    fn convert(sample: &CMSampleBuffer) -> Option<Vec<i16>> {
        let format = sample.format_description()?;
        let channels = format.audio_channel_count().unwrap_or(2) as usize;
        let list = sample.audio_buffer_list().ok()?;
        let float = format.audio_is_float();
        let buffers: Vec<Vec<f32>> = (0..list.num_buffers())
            .filter_map(|i| list.get(i))
            .map(|b| {
                let bytes = b.data();
                if float {
                    bytes
                        .chunks_exact(4)
                        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                        .collect()
                } else {
                    bytes
                        .chunks_exact(2)
                        .map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32_768.0)
                        .collect()
                }
            })
            .collect();
        let per_buffer = if buffers.len() == 1 { channels } else { 1 };
        Some(interleave_stereo(&buffers, per_buffer))
    }
}

#[cfg(not(target_os = "macos"))]
mod system {
    pub fn start(_tx: tokio::sync::mpsc::UnboundedSender<Vec<i16>>) -> anyhow::Result<()> {
        anyhow::bail!("system audio capture is only implemented on macOS so far; use --audio tone")
    }
}

/// Ask Opus for stereo music quality instead of WebRTC's mono voice default.
///
/// Adds `stereo=1; sprop-stereo=1; maxaveragebitrate=…; usedtx=0` to the
/// Opus format line. With two channels WebRTC also switches the encoder from
/// "voice" to "audio" mode.
pub fn opus_music_sdp(sdp: &str, kbps: u32) -> String {
    let payload = sdp.lines().find_map(|line| {
        let rest = line.strip_prefix("a=rtpmap:")?;
        let (pt, codec) = rest.split_once(' ')?;
        codec
            .to_ascii_lowercase()
            .starts_with("opus/")
            .then_some(pt)
    });
    let Some(pt) = payload else {
        return sdp.to_owned();
    };
    let fmtp = format!("a=fmtp:{pt} ");
    let extra = [
        "stereo=1".to_owned(),
        "sprop-stereo=1".to_owned(),
        format!("maxaveragebitrate={}", kbps * 1000),
        "usedtx=0".to_owned(),
    ];
    let mut out = String::with_capacity(sdp.len() + 96);
    for line in sdp.split_inclusive("\r\n") {
        let body = line.trim_end_matches("\r\n");
        if let Some(params) = body.strip_prefix(&fmtp) {
            let mut kept: Vec<&str> = params
                .split(';')
                .map(str::trim)
                .filter(|p| {
                    let key = p.split('=').next().unwrap_or("");
                    !p.is_empty()
                        && !["stereo", "sprop-stereo", "maxaveragebitrate", "usedtx"].contains(&key)
                })
                .collect();
            kept.extend(extra.iter().map(String::as_str));
            out.push_str(&fmtp);
            out.push_str(&kept.join(";"));
            out.push_str(&line[body.len()..]);
        } else {
            out.push_str(line);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_line_gets_stereo_music_settings() {
        let sdp = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111 63\r\na=rtpmap:111 opus/48000/2\r\n\
                   a=fmtp:111 minptime=10;useinbandfec=1;stereo=0\r\na=rtpmap:63 red/48000/2\r\n\
                   a=fmtp:63 111/111\r\n";
        let out = opus_music_sdp(sdp, 128);
        assert!(out.contains(
            "a=fmtp:111 minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1;\
             maxaveragebitrate=128000;usedtx=0\r\n"
        ));
        assert!(
            out.contains("a=fmtp:63 111/111\r\n"),
            "other codecs untouched"
        );
        assert_eq!(
            opus_music_sdp(&out, 128),
            out,
            "applying twice changes nothing"
        );
    }

    #[test]
    fn sdp_without_opus_is_unchanged() {
        let sdp = "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=rtpmap:96 VP8/90000\r\n";
        assert_eq!(opus_music_sdp(sdp, 128), sdp);
    }

    #[test]
    fn planar_interleaved_and_mono_all_become_stereo() {
        let planar = vec![vec![0.5, -0.5], vec![1.0, 0.0]];
        assert_eq!(interleave_stereo(&planar, 1), [16383, 32767, -16383, 0]);
        let interleaved = vec![vec![0.5, 1.0, -0.5, 0.0]];
        assert_eq!(
            interleave_stereo(&interleaved, 2),
            [16383, 32767, -16383, 0]
        );
        let mono = vec![vec![0.5, -2.0]];
        assert_eq!(interleave_stereo(&mono, 1), [16383, 16383, -32767, -32767]);
    }

    #[test]
    fn onset_needs_quiet_before_a_loud_frame() {
        let mut d = OnsetDetector::default();
        assert!(!d.push(20_000), "loud at the very start isn't an onset");
        for _ in 0..19 {
            assert!(!d.push(10));
        }
        assert!(!d.push(20_000), "only 190 ms of quiet");
        for _ in 0..20 {
            d.push(10);
        }
        assert!(d.push(20_000));
        assert!(!d.push(20_000), "the rest of the beep isn't a new onset");
    }

    #[test]
    fn beeps_pair_with_the_newest_earlier_send() {
        let mut sent: VecDeque<u64> = [1_000_000, 1_500_000, 2_000_000].into();
        assert_eq!(match_beep(&mut sent, 1_540_000), Some(40_000));
        assert_eq!(sent, [2_000_000], "older beeps are consumed");
        assert_eq!(match_beep(&mut sent, 1_900_000), None, "nothing sent yet");
        assert_eq!(
            match_beep(&mut sent, 2_700_000),
            None,
            "too late to be this beep"
        );
    }

    #[test]
    fn levels() {
        assert_eq!(dbfs(0), None);
        assert!((dbfs(32_768).unwrap()).abs() < 1e-9);
        assert!((dbfs(16_384).unwrap() + 6.02).abs() < 0.01);
    }
}
