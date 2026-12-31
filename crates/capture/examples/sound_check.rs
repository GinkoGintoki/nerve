//! Checks recording the computer's sound: hears another program, but not
//! itself. Start the other program first, not from this one (Windows leaves
//! out what we started, too):
//!
//! ```sh
//! cargo run -p nerve-capture --example sound_check -- play 440 20 &
//! cargo run -p nerve-capture --example sound_check -- check 440
//! ```
//!
//! On Windows, with a window's number: hears the program of that window, but
//! neither another one nor itself (`check-program-sound.ps1`).
//!
//! On macOS the other program must not come from the same shell either: use
//! `launchctl submit` as CI does (`ci.yml`). There it also captures the first
//! screen (picture and sound come together), which needs the "screen
//! recording" permission.

use std::f32::consts::TAU;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use nerve_capture::{BLOCK, RATE};

/// What we play ourselves meanwhile.
const OWN: f32 = 1_000.0;
const SECONDS: u64 = 4;
/// Long enough for a program that starts playing only after we listen.
const WINDOW_SECONDS: u64 = 8;
const USAGE: &str = "usage: sound_check play HZ SECONDS | beep HZ SECONDS | check HZ | \
    window ID HZ OTHER-HZ | refused ID | delay HZ [ID]";

fn main() -> anyhow::Result<()> {
    env_logger::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["play", hz, seconds] => {
            // Left only, to see that the sides stay apart.
            let _sound = play(hz.parse()?, [0.25, 0.0], false)?;
            std::thread::sleep(Duration::from_secs(seconds.parse()?));
            Ok(())
        }
        ["beep", hz, seconds] => {
            let _sound = play(hz.parse()?, [0.25, 0.0], true)?;
            std::thread::sleep(Duration::from_secs(seconds.parse()?));
            Ok(())
        }
        ["check", hz] => check(None, hz.parse()?, None, SECONDS),
        ["window", id, hz, other] => {
            let other = Some(other.parse()?);
            check(Some(id.parse()?), hz.parse()?, other, WINDOW_SECONDS)
        }
        ["refused", id] => match record(Some(id.parse()?), |_| ()) {
            Ok(_) => anyhow::bail!("it was recorded"),
            Err(why) => {
                println!("refused: {why:#}");
                Ok(())
            }
        },
        ["delay", hz] => delay(None, hz.parse()?),
        ["delay", hz, id] => delay(Some(id.parse()?), hz.parse()?),
        _ => anyhow::bail!(USAGE),
    }
}

/// How late the beeps arrive, which begin with each second of the clock.
fn delay(window: Option<u64>, hz: f32) -> anyhow::Result<()> {
    let blocks = Arc::new(Mutex::new(Vec::<(Duration, f32)>::new()));
    let log = blocks.clone();
    let recording = record(window, move |block| {
        let left: Vec<i16> = block.iter().step_by(2).copied().collect();
        log.lock().unwrap().push((clock(), level(&left, hz)));
    })?;
    std::thread::sleep(Duration::from_secs(WINDOW_SECONDS));
    drop(recording);
    let blocks = blocks.lock().unwrap();
    let begins = blocks
        .windows(2)
        .filter(|b| b[0].1 < -20.0 && b[1].1 >= -20.0);
    let mut late: Vec<f64> = begins.map(|b| b[1].0.subsec_nanos() as f64 / 1e6).collect();
    anyhow::ensure!(late.len() as u64 >= WINDOW_SECONDS - 3, "beeps: {late:?}");
    late.sort_by(f64::total_cmp);
    println!("{} beeps, {:.0} ms late", late.len(), late[late.len() / 2]);
    Ok(())
}

fn clock() -> Duration {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    now.expect("a clock that is right")
}

/// Hears `hz`, from this window's program if given, but not `another`.
fn check(window: Option<u64>, hz: f32, another: Option<f32>, seconds: u64) -> anyhow::Result<()> {
    let _own = play(OWN, [0.25, 0.25], false)?;
    let recorded = Arc::new(Mutex::new(Vec::<i16>::new()));
    let log = recorded.clone();
    let recording = record(window, move |block| log.lock().unwrap().extend(block))?;
    std::thread::sleep(Duration::from_secs(seconds));
    drop(recording);
    let recorded = recorded.lock().unwrap();
    let time = recorded.len() as f64 / BLOCK as f64 / 100.0;
    println!("recorded {time:.2} s of sound in {seconds} s");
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
    if let Some(another) = another {
        let another = level(&left, another).max(level(&right, another));
        println!("one that isn't shared: {another:.0} dB");
        anyhow::ensure!(another < -60.0, "a program that isn't shared is heard");
    }
    anyhow::ensure!(other[0] > -30.0, "the other program isn't heard");
    anyhow::ensure!(other[0] < -9.0, "the other program is heard twice");
    anyhow::ensure!(other[1] < other[0] - 30.0, "left and right got mixed up");
    anyhow::ensure!(own < -60.0, "we hear ourselves");
    anyhow::ensure!((time - seconds as f64).abs() < 0.3, "wrong amount of sound");
    println!("sound check passed");
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn record(
    window: Option<u64>,
    on_sound: impl FnMut(&[i16]) + Send + 'static,
) -> anyhow::Result<impl Sized> {
    use nerve_capture::sound::{Whose, record};
    record(window.map_or(Whose::Everyone, Whose::Window), on_sound)
}

#[cfg(target_os = "macos")]
fn record(
    _window: Option<u64>,
    on_sound: impl FnMut(&[i16]) + Send + 'static,
) -> anyhow::Result<impl Sized> {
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

/// Play a tone on the default device, this loud on the left and right. With
/// `beeps`, only in the first half of each second of the clock.
fn play(hz: f32, volume: [f32; 2], beeps: bool) -> anyhow::Result<cpal::Stream> {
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
            let start = clock().subsec_nanos() as u64 * RATE as u64 / 1_000_000_000;
            for (at, pair) in out.chunks_exact_mut(2).enumerate() {
                let on = !beeps || (start + at as u64) % (RATE as u64) < RATE as u64 / 2;
                // Whole Hz repeat every second, which keeps this exact.
                let sample = (n as f32 / RATE as f32 * hz * TAU).sin();
                n = (n + 1) % RATE as u64;
                pair.copy_from_slice(&volume.map(|v| if on { v * sample } else { 0.0 }));
            }
        },
        |err| eprintln!("playing: {err}"),
        None,
    )?;
    stream.play()?;
    Ok(stream)
}
