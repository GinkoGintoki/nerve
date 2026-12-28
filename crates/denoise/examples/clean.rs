//! Cleans a recording and says what that costs:
//! `cargo run --release -p nerve-denoise --example clean -- IN OUT [live]`.
//! Both are raw sound: 48 kHz, one channel, 16 bit, no header. With `live` a
//! frame is handed over every 10 ms, as from a microphone, and the times also
//! contain the wait for a busy processor.

use std::time::{Duration, Instant};

use nerve_denoise::{Denoiser, FRAME, Model};

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let (Some(from), Some(to)) = (args.next(), args.next()) else {
        anyhow::bail!("clean IN OUT [live]");
    };
    let live = args.next().is_some_and(|arg| arg == "live");
    let start = Instant::now();
    let model = Model::load()?;
    let loaded = start.elapsed();
    let start = Instant::now();
    let mut denoiser = Denoiser::new(&model)?;
    let started = start.elapsed();

    let sound: Vec<f32> = std::fs::read(from)?
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32_768.0)
        .collect();
    let mut out = Vec::with_capacity(sound.len() * 2);
    let mut times = Vec::new();
    let begin = Instant::now();
    for (i, frame) in sound.chunks_exact(FRAME).enumerate() {
        let mut frame: [f32; FRAME] = frame.try_into()?;
        let mut start = Instant::now();
        if live {
            start = begin + Duration::from_millis(10) * i as u32;
            std::thread::sleep(start.saturating_duration_since(Instant::now()));
        }
        denoiser.process(&mut frame)?;
        times.push(start.elapsed().as_secs_f64() * 1e3);
        for s in frame {
            out.extend(((s * 32_768.0).round() as i16).to_le_bytes());
        }
    }
    std::fs::write(to, out)?;
    let average = times.iter().sum::<f64>() / times.len() as f64;
    times.sort_by(f64::total_cmp);
    println!(
        "loaded in {loaded:.0?}, started in {started:.0?}; a frame of 10 ms takes {average:.2} ms \
         on average, {:.2} ms at the 99th percentile, {:.2} ms at most",
        times[times.len() * 99 / 100],
        times[times.len() - 1],
    );
    Ok(())
}
