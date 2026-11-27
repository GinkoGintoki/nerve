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

    pub fn line(&self) -> String {
        format!(
            "[{:>3}s] capture {:>2} fps {}x{} | encode {}x{} {:>4.1} fps {:.1} Mbps {:.1} ms ({}, {}) limit={} | decode {:>4.1} fps {:.1} ms ({}) | painted {:>2} fps | delay p50 {:.0} ms p95 {:.0} ms | lost {} | cpu {:.0}% rss {:.0} MB",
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
        ]
    }
}

/// Accumulates samples to compute bitrate deltas and the final summary.
#[derive(Default)]
pub struct SampleWindow {
    last_bytes: u64,
    samples: Vec<Sample>,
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
        self.samples.push(sample.clone());
    }

    /// Medians over the run, skipping the first 3 seconds of ramp-up.
    pub fn summary(&self, args: &Args) -> String {
        let steady: Vec<&Sample> = self.samples.iter().skip(3).collect();
        let m = |f: fn(&Sample) -> f64| median(steady.iter().map(|s| f(s)).collect());
        let last = self.samples.last().cloned().unwrap_or_default();
        let max_rss = steady.iter().map(|s| s.rss_mb).fold(0.0, f64::max);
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
             packets lost (total)      : {}",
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
        )
    }
}
