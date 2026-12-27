//! Saves the app's own sounds as WAV files, to listen to them:
//! `cargo run -p nerve-voice --example sounds -- <folder>`. With `play` after
//! the folder, they also come out of the speakers, one after the other.

use std::path::Path;
use std::time::Duration;

use nerve_voice::RATE;
use nerve_voice::sounds::{Player, Sound};

fn main() -> std::io::Result<()> {
    let mut args = std::env::args().skip(1);
    let folder = args.next().unwrap_or_else(|| "sounds".into());
    let play = args.next().is_some_and(|a| a == "play");
    std::fs::create_dir_all(&folder)?;
    let player = Player::default();
    let mut all = Vec::new();
    for sound in Sound::ALL {
        let samples = sound.samples();
        save(&Path::new(&folder).join(format!("{sound:?}.wav")), &samples)?;
        println!("{sound:?}: {} ms", samples.len() * 1000 / RATE as usize);
        if play {
            player.play(sound);
            std::thread::sleep(Duration::from_millis(1200));
        }
        all.extend(samples);
        all.resize(all.len() + RATE as usize * 7 / 10, 0.);
    }
    save(&Path::new(&folder).join("all.wav"), &all)
}

/// 16 bits, mono.
fn save(path: &Path, samples: &[f32]) -> std::io::Result<()> {
    let bytes = samples.len() as u32 * 2;
    let mut wav = Vec::with_capacity(44 + bytes as usize);
    wav.extend(b"RIFF");
    wav.extend((36 + bytes).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    for value in [1u16, 1] {
        wav.extend(value.to_le_bytes());
    }
    wav.extend(RATE.to_le_bytes());
    wav.extend((RATE * 2).to_le_bytes());
    for value in [2u16, 16] {
        wav.extend(value.to_le_bytes());
    }
    wav.extend(b"data");
    wav.extend(bytes.to_le_bytes());
    for sample in samples {
        wav.extend(((sample * 32_767.) as i16).to_le_bytes());
    }
    std::fs::write(path, wav)
}
