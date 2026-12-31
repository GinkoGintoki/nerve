//! Records what the computer plays (games, videos, music) for a shared
//! screen, without Nerve's own sound: otherwise everyone in the call would
//! hear themselves back. For a shared window, only what its program plays.
//!
//! - Windows 10 (2004) and newer: WASAPI process loopback, "everything but
//!   this program and what it started", or only a program and what it started.
//! - Linux: PipeWire, connected to every other program that plays something,
//!   also for a window: with the desktop's own picker, nobody says which
//!   program that belongs to.
//! - macOS: not here; the sound comes with the picture (`mac.rs`).

#[cfg(target_os = "linux")]
use crate::linux as system;
#[cfg(windows)]
use crate::windows as system;

#[cfg(not(any(windows, target_os = "linux")))]
mod system {
    use std::sync::atomic::AtomicBool;

    pub fn record(
        _everyone: super::Part,
        _stopped: &AtomicBool,
        _on_open: &mut dyn FnMut(),
        _on_sound: &mut dyn FnMut(&[i16]),
    ) -> anyhow::Result<()> {
        anyhow::bail!("Nerve can't record this system's sound yet")
    }
}

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};

use crate::blocks::Blocks;

/// Whose sound to record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Whose {
    /// All that you hear, except Nerve.
    Everyone,
    /// The program that this window belongs to (see [`ALONE`]).
    Window(u64),
}

/// Whether a window's program can be recorded alone. Otherwise a window comes
/// with everyone's sound.
pub const ALONE: bool = cfg!(windows);

/// What one recording of the system's can deliver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Part {
    Everyone,
    /// This process and those it started itself, but not what they started.
    #[cfg(windows)]
    Process(u32),
}

/// Recording, until dropped.
pub struct Recording(pub(crate) Arc<AtomicBool>);

impl Drop for Recording {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Start recording. `on_block` gets [`BLOCK`](crate::BLOCK) samples (left/right pairs,
/// interleaved) every 10 ms, silence included.
pub fn record(
    whose: Whose,
    on_block: impl FnMut(&[i16]) + Send + 'static,
) -> anyhow::Result<Recording> {
    match whose {
        #[cfg(windows)]
        Whose::Window(id) => crate::together::record(id, on_block),
        _ => record_part(Part::Everyone, on_block),
    }
}

pub(crate) fn record_part(
    part: Part,
    on_block: impl FnMut(&[i16]) + Send + 'static,
) -> anyhow::Result<Recording> {
    let stopped = Arc::new(AtomicBool::new(false));
    let recording = Recording(stopped.clone());
    let (started, result) = mpsc::channel();
    std::thread::Builder::new()
        .name("nerve-sound".into())
        .spawn(move || keep_recording(part, &stopped, started, on_block))
        .context("starting to record the computer's sound")?;
    result
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| anyhow!("recording the computer's sound didn't start"))??;
    Ok(recording)
}

fn keep_recording(
    part: Part,
    stopped: &AtomicBool,
    started: mpsc::Sender<anyhow::Result<()>>,
    on_block: impl FnMut(&[i16]),
) {
    let mut opened = false;
    let mut blocks = Blocks::new(Instant::now(), on_block);
    loop {
        let result = system::record(
            part,
            stopped,
            &mut || {
                opened = true;
                let _ = started.send(Ok(()));
            },
            &mut |sound| {
                let now = Instant::now();
                match sound {
                    [] => blocks.quiet(now),
                    sound => blocks.push(sound, now),
                }
            },
        );
        match result {
            Ok(()) => return,
            Err(err) if !opened => {
                let _ = started.send(Err(err));
                return;
            }
            // E.g. the sound system restarted: try again in a moment.
            Err(err) => log::warn!("recording the computer's sound: {err:#}"),
        }
        for _ in 0..25 {
            if stopped.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
            blocks.quiet(Instant::now());
        }
    }
}
