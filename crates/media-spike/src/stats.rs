//! Per-second measurements and the end-of-run summary.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::Args;

/// Frames the UI actually painted; incremented by the view.
pub static PAINTED: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Default)]
pub struct Sample {
    pub second: u64,
    pub source_size: (u32, u32),
    pub captured: u64,
    pub encoded_size: (u32, u32),
    pub encode_fps: f64,
    pub encode_ms_avg: f64,
    pub encoder: String,
    pub codec: String,
    pub limitation: String,
    pub bytes_sent: u64,
    pub bitrate_mbps: f64,
    pub decode_fps: f64,
    pub decode_ms_avg: f64,
    pub decoder: String,
    pub decoded: u64,
    pub painted: u64,
    pub packets_lost: i64,
    /// Capture → decoded delay percentiles this second, in ms.
    pub delay_p50_ms: f64,
    pub delay_p95_ms: f64,
    pub cpu_percent: f32,
    pub rss_mb: f64,

    // Sound. `*_total` fields are WebRTC's running counters; the window
    // turns them into per-second values.
    pub audio_codec: String,
    pub audio_bytes_sent: u64,
    pub audio_samples_total: u64,
    pub audio_concealed_total: u64,
    pub audio_jitter_delay_total: f64,
    pub audio_jitter_count_total: u64,
    pub audio_packets_lost: i64,
    pub audio_frames_sent: u64,
    pub audio_frames_received: u64,
    pub audio_send_peak: u32,
    pub audio_receive_peak: u32,
    /// Beep (or sharp system sound) sent → heard delays this second, in ms.
    pub audio_delays_ms: Vec<f64>,
    pub audio_kbps: f64,
    /// Share of played samples WebRTC had to invent (lost or late audio).
    pub audio_glitch_pct: f64,
    /// Average time decoded audio waited in the jitter buffer.
    pub audio_jitter_ms: f64,
}

fn level(peak: u32) -> String {
    match crate::audio::dbfs(peak) {
        Some(db) if db > -60.0 => format!("{db:.0} dB"),
        _ => "silent".into(),
    }
}

fn delay_text(delays: &[f64]) -> String {
    if delays.is_empty() {
        return "n/a".into();
    }
    let mut sorted = delays.to_vec();
    sorted.sort_by(f64::total_cmp);
    format!("{:.0} ms", sorted[sorted.len() / 2])
}

fn percentile(sorted: &[u64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let index = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[index] as f64 / 1000.0
}

impl Sample {
    pub fn set_delays(&mut self, mut delays_us: Vec<u64>) {
        delays_us.sort_unstable();
        self.delay_p50_ms = percentile(&delays_us, 0.50);
        self.delay_p95_ms = percentile(&delays_us, 0.95);
    }

    pub fn set_audio_delays(&mut self, delays_us: Vec<u64>) {
        self.audio_delays_ms = delays_us.into_iter().map(|d| d as f64 / 1000.0).collect();
    }

    fn audio_line(&self) -> String {
        if self.audio_frames_sent == 0 && self.audio_frames_received == 0 {
            return "sound off".into();
        }
        format!(
            "sound {} {:.0} kbps  ·  delay {}  ·  glitches {:.1}%  ·  jitter buffer {:.0} ms  ·  level sent {} / heard {}",
            if self.audio_codec.is_empty() {
                "?"
            } else {
                &self.audio_codec
            },
            self.audio_kbps,
            delay_text(&self.audio_delays_ms),
            self.audio_glitch_pct,
            self.audio_jitter_ms,
            level(self.audio_send_peak),
            level(self.audio_receive_peak),
        )
    }

    pub fn line(&self) -> String {
        format!(
            "[{:>3}s] capture {:>2} fps {}x{} | encode {}x{} {:>4.1} fps {:.1} Mbps {:.1} ms ({}, {}) limit={} | decode {:>4.1} fps {:.1} ms ({}) | painted {:>2} fps | delay p50 {:.0} ms p95 {:.0} ms | lost {} | cpu {:.0}% rss {:.0} MB | {} ({}/{} frames, lost {})",
            self.second,
            self.captured,
            self.source_size.0,
            self.source_size.1,
            self.encoded_size.0,
            self.encoded_size.1,
            self.encode_fps,
            self.bitrate_mbps,
            self.encode_ms_avg,
            self.codec,
            self.encoder,
            self.limitation,
            self.decode_fps,
            self.decode_ms_avg,
            self.decoder,
            self.painted,
            self.delay_p50_ms,
            self.delay_p95_ms,
            self.packets_lost,
            self.cpu_percent,
            self.rss_mb,
            self.audio_line(),
            self.audio_frames_sent,
            self.audio_frames_received,
            self.audio_packets_lost,
        )
    }

    /// Short lines for the on-screen overlay.
    pub fn overlay(&self) -> Vec<String> {
        vec![
            format!(
                "{} via {}  ·  {}x{} @ {:.0} fps  ·  {:.1} Mbps",
                self.codec,
                self.encoder,
                self.encoded_size.0,
                self.encoded_size.1,
                self.encode_fps,
                self.bitrate_mbps
            ),
            format!(
                "capture {} fps ({}x{})  ·  painted {} fps  ·  decoder {}",
                self.captured, self.source_size.0, self.source_size.1, self.painted, self.decoder
            ),
            format!(
                "delay capture→decoded p50 {:.0} ms, p95 {:.0} ms  ·  encode {:.1} ms, decode {:.1} ms",
                self.delay_p50_ms, self.delay_p95_ms, self.encode_ms_avg, self.decode_ms_avg
            ),
            format!(
                "cpu {:.0}% of one core  ·  memory {:.0} MB  ·  limited by: {}",
                self.cpu_percent, self.rss_mb, self.limitation
            ),
            self.audio_line(),
        ]
    }
}

/// Accumulates samples to compute bitrate deltas and the final summary.
#[derive(Default)]
pub struct SampleWindow {
    last_bytes: u64,
    last: Sample,
    samples: Vec<Sample>,
    audio_delays_ms: Vec<f64>,
}

fn median(mut values: Vec<f64>) -> f64 {
    values.retain(|v| v.is_finite());
    if values.is_empty() {
        return f64::NAN;
    }
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

impl SampleWindow {
    pub fn push(&mut self, sample: &mut Sample) {
        sample.bitrate_mbps = sample.bytes_sent.saturating_sub(self.last_bytes) as f64 * 8.0 / 1e6;
        self.last_bytes = sample.bytes_sent;
        sample.painted = PAINTED.swap(0, Ordering::Relaxed);

        let last = &self.last;
        sample.audio_kbps = sample
            .audio_bytes_sent
            .saturating_sub(last.audio_bytes_sent) as f64
            * 8.0
            / 1e3;
        let samples = sample
            .audio_samples_total
            .saturating_sub(last.audio_samples_total);
        let concealed = sample
            .audio_concealed_total
            .saturating_sub(last.audio_concealed_total);
        sample.audio_glitch_pct = if samples > 0 {
            concealed as f64 * 100.0 / samples as f64
        } else {
            0.0
        };
        let emitted = sample
            .audio_jitter_count_total
            .saturating_sub(last.audio_jitter_count_total);
        sample.audio_jitter_ms = if emitted > 0 {
            (sample.audio_jitter_delay_total - last.audio_jitter_delay_total) * 1000.0
                / emitted as f64
        } else {
            0.0
        };
        self.last = sample.clone();
        if self.samples.len() >= 3 {
            self.audio_delays_ms
                .extend_from_slice(&sample.audio_delays_ms);
        }
        self.samples.push(sample.clone());
    }

    /// Medians over the run, skipping the first 3 seconds of ramp-up.
    pub fn summary(&self, args: &Args) -> String {
        let steady: Vec<&Sample> = self.samples.iter().skip(3).collect();
        let m = |f: fn(&Sample) -> f64| median(steady.iter().map(|s| f(s)).collect());
        let last = self.samples.last().cloned().unwrap_or_default();
        let max_rss = steady.iter().map(|s| s.rss_mb).fold(0.0, f64::max);
        let mut audio_delays = self.audio_delays_ms.clone();
        audio_delays.sort_by(f64::total_cmp);
        let pick = |p: f64| {
            audio_delays
                .get(((audio_delays.len() as f64 - 1.0) * p).round() as usize)
                .map_or("n/a".to_owned(), |d| format!("{d:.0} ms"))
        };
        let first = steady.first().copied().cloned().unwrap_or_default();
        let played = last
            .audio_samples_total
            .saturating_sub(first.audio_samples_total);
        let invented = last
            .audio_concealed_total
            .saturating_sub(first.audio_concealed_total);
        let glitch_pct = if played > 0 {
            invented as f64 * 100.0 / played as f64
        } else {
            0.0
        };
        format!(
            "\n=== summary ({} s steady state, source={:?}, codec={:?}, encoder={:?}, target {:.0} Mbps @ {} fps) ===\n\
             codec / encoder / decoder : {} / {} / {}\n\
             source size               : {}x{}\n\
             encoded size              : {}x{}\n\
             capture fps (median)      : {:.0}\n\
             encode fps (median)       : {:.1}\n\
             decode fps (median)       : {:.1}\n\
             painted fps (median)      : {:.0}\n\
             bitrate (median)          : {:.1} Mbps\n\
             encode time (median)      : {:.1} ms/frame\n\
             decode time (median)      : {:.1} ms/frame\n\
             delay capture→decoded     : p50 {:.0} ms, p95 {:.0} ms (medians of per-second values)\n\
             cpu (median)              : {:.0}% of one core\n\
             memory (max)              : {:.0} MB\n\
             quality limited by        : {}\n\
             packets lost (total)      : {}\n\
             sound codec               : {}\n\
             sound source              : {:?}\n\
             sound bitrate (median)    : {:.0} kbps\n\
             sound delay sent→heard    : p50 {}, p95 {} ({} beeps)\n\
             sound glitches            : {:.2}% of samples concealed\n\
             sound jitter buffer       : {:.0} ms (median)\n\
             sound frames/s (median)   : {:.0} sent, {:.0} received\n\
             sound packets lost        : {}",
            steady.len(),
            args.source,
            args.codec,
            args.encoder,
            args.bitrate_mbps,
            args.fps,
            last.codec,
            last.encoder,
            last.decoder,
            last.source_size.0,
            last.source_size.1,
            last.encoded_size.0,
            last.encoded_size.1,
            m(|s| s.captured as f64),
            m(|s| s.encode_fps),
            m(|s| s.decode_fps),
            m(|s| s.painted as f64),
            m(|s| s.bitrate_mbps),
            m(|s| s.encode_ms_avg),
            m(|s| s.decode_ms_avg),
            m(|s| s.delay_p50_ms),
            m(|s| s.delay_p95_ms),
            m(|s| s.cpu_percent as f64),
            max_rss,
            last.limitation,
            last.packets_lost,
            last.audio_codec,
            args.audio_source(),
            m(|s| s.audio_kbps),
            pick(0.5),
            pick(0.95),
            audio_delays.len(),
            glitch_pct,
            m(|s| s.audio_jitter_ms),
            m(|s| s.audio_frames_sent as f64),
            m(|s| s.audio_frames_received as f64),
            last.audio_packets_lost,
        )
    }
}
