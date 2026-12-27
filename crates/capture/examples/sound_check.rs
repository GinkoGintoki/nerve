//! Checks recording the computer's sound: hears another program, but not
//! itself. Start the other program first, not from this one (Windows leaves
//! out what we started, too):
//!
//! ```sh
//! cargo run -p nerve-capture --example sound_check -- play 440 20 &
//! cargo run -p nerve-capture --example sound_check -- check 440
//! ```
//!
//! On macOS the other program must not come from the same shell either: use
//! `launchctl submit` as CI does (`ci.yml`). There it also captures the first
//! screen (picture and sound come together), which needs the "screen
//! recording" permission.

use std::f32::consts::TAU;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use nerve_capture::{BLOCK, RATE};

/// What we play ourselves meanwhile.
const OWN: f32 = 1_000.0;
const SECONDS: u64 = 4;

fn main() -> anyhow::Result<()> {
    env_logger::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["play", hz, seconds] => {
            // Left only, to see that the sides stay apart.
            let _sound = play(hz.parse()?, [0.25, 0.0])?;
            std::thread::sleep(Duration::from_secs(seconds.parse()?));
            Ok(())
        }
        ["check", hz] => check(hz.parse()?),
        _ => anyhow::bail!("usage: sound_check play HZ SECONDS | check HZ"),
    }
}

fn check(hz: f32) -> anyhow::Result<()> {
    let _own = play(OWN, [0.25, 0.25])?;
    let recorded = Arc::new(Mutex::new(Vec::<i16>::new()));
    let log = recorded.clone();
    let recording = record(move |block| log.lock().unwrap().extend(block))?;
    std::thread::sleep(Duration::from_secs(SECONDS));
    drop(recording);
    let recorded = recorded.lock().unwrap();
    let time = recorded.len() as f64 / BLOCK as f64 / 100.0;
    println!("recorded {time:.2} s of sound in {SECONDS} s");
    // The last two seconds, when everything surely runs.
    let last = &recorded[recorded.len().saturating_sub(2 * 2 * RATE as usize)..];
    let side = |n: usize| {
        last.iter()
            .skip(n)
            .step_by(2)
            .copied()
            .collect::<Vec<i16>>()
    };
    let (left, right) = (side(0), side(1));
    let other = [level(&left, hz), level(&right, hz)];
    let own = level(&left, OWN).max(level(&right, OWN));
    println!(
        "the other program: {:.0} dB left, {:.0} dB right",
        other[0], other[1]
    );
    println!("ourselves: {own:.0} dB");
    anyhow::ensure!(other[0] > -30.0, "the other program isn't heard");
    anyhow::ensure!(other[1] < other[0] - 30.0, "left and right got mixed up");
    anyhow::ensure!(own < -60.0, "we hear ourselves");
    anyhow::ensure!((time - SECONDS as f64).abs() < 0.3, "wrong amount of sound");
    println!("sound check passed");
    Ok(())
}

#[cfg(not(target_os = "macos"))]
use nerve_capture::sound::record;

#[cfg(target_os = "macos")]
fn record(on_sound: impl FnMut(&[i16]) + Send + 'static) -> anyhow::Result<impl Sized> {
    use nerve_capture::mac::{Capture, Options, Output, Picture, first_screen};

    /// Says what it saw when the check is done.
    struct Seen(Option<Capture>, Arc<Mutex<(u32, u32, u32)>>);
    impl Drop for Seen {
        fn drop(&mut self) {
            self.0 = None;
            let (count, width, height) = *self.1.lock().unwrap();
            let fps = count as f64 / SECONDS as f64;
            println!("captured {width}x{height} at {fps:.1} fps (asked for 30)");
        }
    }

    let seen = Arc::new(Mutex::new((0, 0, 0)));
    let log = seen.clone();
    let output = Output {
        on_picture: Box::new(move |picture: Picture| {
            let mut seen = log.lock().unwrap();
            *seen = (seen.0 + 1, picture.width, picture.height);
        }),
        on_sound: Box::new(on_sound),
        on_end: Box::new(|why| eprintln!("capture ended: {why}")),
    };
    let options = Options {
        max_height: 1080,
        fps: 30,
        sound: true,
    };
    Ok(Seen(Some(first_screen(options, output)?), seen))
}

/// How loud `hz` is in `samples`, in dB (0 = as loud as can be).
fn level(samples: &[i16], hz: f32) -> f32 {
    let (mut re, mut im) = (0.0f64, 0.0f64);
    for (n, sample) in samples.iter().enumerate() {
        let angle = std::f64::consts::TAU * hz as f64 * n as f64 / RATE as f64;
        re += *sample as f64 / 32_768.0 * angle.cos();
        im += *sample as f64 / 32_768.0 * angle.sin();
    }
    let amplitude = 2.0 * re.hypot(im) / samples.len().max(1) as f64;
    20.0 * amplitude.max(1e-6).log10() as f32
}

/// Play a tone on the default device, this loud on the left and right.
fn play(hz: f32, volume: [f32; 2]) -> anyhow::Result<cpal::Stream> {
    let device = cpal::default_host()
        .default_output_device()
        .ok_or_else(|| anyhow::anyhow!("this computer has no sound device"))?;
    let config = cpal::StreamConfig {
        channels: 2,
        sample_rate: RATE,
        buffer_size: cpal::BufferSize::Default,
    };
    let mut n = 0u64;
    let stream = device.build_output_stream::<f32, _, _>(
        config,
        move |out, _| {
            for pair in out.chunks_exact_mut(2) {
                // Whole Hz repeat every second, which keeps this exact.
                let sample = (n as f32 / RATE as f32 * hz * TAU).sin();
                n = (n + 1) % RATE as u64;
                pair.copy_from_slice(&volume.map(|v| v * sample));
            }
        },
        |err| eprintln!("playing: {err}"),
        None,
    )?;
    stream.play()?;
    Ok(stream)
}
