//! A window's program, recorded in several parts if it has to be (see
//! [`further_down`](crate::program::further_down)) and mixed.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;

use crate::sound::{Part, Recording, record_part};
use crate::{BLOCK, program};

/// How often to look for processes that have begun to play.
const LOOK_EVERY: Duration = Duration::from_millis(500);

/// Sound of one more process that waits to be mixed in.
#[derive(Default)]
struct Waiting(VecDeque<[i16; BLOCK]>);

impl Waiting {
    /// Two recordings don't deliver at the same moments. One that ran ahead
    /// for once may not stay behind for good.
    const MOST: usize = 5;

    fn push(&mut self, block: &[i16]) {
        if self.0.len() == Self::MOST {
            self.0.pop_front();
        }
        self.0.extend(<[i16; BLOCK]>::try_from(block));
    }

    fn mix_into(&mut self, sound: &mut [i16; BLOCK]) {
        for (to, from) in sound.iter_mut().zip(self.0.pop_front().iter().flatten()) {
            *to = to.saturating_add(*from);
        }
    }
}

type Shared = Arc<Mutex<Waiting>>;

/// Record the program that this window belongs to; see
/// [`sound::record`](crate::sound::record).
pub fn record(
    window: u64,
    mut on_block: impl FnMut(&[i16]) + Send + 'static,
) -> anyhow::Result<Recording> {
    let program = program::of_window(window)?;
    log::info!("recording only what process {program} and those it started play");
    let more = Arc::new(Mutex::new(Vec::<Shared>::new()));
    let mixed = more.clone();
    // Delivers silence, too, so it can set the pace.
    let recording = record_part(Part::Process(program), move |block| {
        let mut sound = [0; BLOCK];
        sound.copy_from_slice(block);
        for waiting in &*mixed.lock().unwrap() {
            waiting.lock().unwrap().mix_into(&mut sound);
        }
        on_block(&sound);
    })?;
    let stopped = recording.0.clone();
    std::thread::Builder::new()
        .name("nerve-programs".into())
        .spawn(move || {
            let _ = wasapi::initialize_mta();
            let mut parts = HashMap::new();
            while !stopped.load(Ordering::Relaxed) {
                match program::further_down(program) {
                    Ok(processes) => {
                        update(&mut parts, &processes);
                        let running = parts.values().flatten();
                        *more.lock().unwrap() = running.map(|(_, w)| w.clone()).collect();
                    }
                    Err(err) => log::debug!("looking for what else plays: {err:#}"),
                }
                std::thread::sleep(LOOK_EVERY);
            }
        })
        .context("looking for the program's processes")?;
    Ok(recording)
}

/// Record these processes, and no others any more. `None`: it didn't work, so
/// don't try over and over.
fn update(parts: &mut HashMap<u32, Option<(Recording, Shared)>>, processes: &[u32]) {
    parts.retain(|process, _| processes.contains(process));
    for &process in processes {
        parts.entry(process).or_insert_with(|| {
            let waiting = Shared::default();
            let filled = waiting.clone();
            let part = record_part(Part::Process(process), move |block| {
                filled.lock().unwrap().push(block);
            });
            match part {
                Ok(recording) => {
                    log::info!("recording process {process}, too");
                    Some((recording, waiting))
                }
                Err(err) => {
                    log::warn!("recording process {process}: {err:#}");
                    None
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_are_mixed_and_never_fall_far_behind() {
        let mut waiting = Waiting::default();
        let mut sound = [7; BLOCK];
        waiting.mix_into(&mut sound);
        assert_eq!(sound, [7; BLOCK], "nothing came yet");

        for n in 1..=8 {
            waiting.push(&[n * 100; BLOCK]);
        }
        waiting.mix_into(&mut sound);
        assert_eq!(sound, [407; BLOCK], "the last five are left");

        waiting.push(&[i16::MAX; BLOCK]);
        for _ in 0..5 {
            sound = [30_000; BLOCK];
            waiting.mix_into(&mut sound);
        }
        assert_eq!(sound, [i16::MAX; BLOCK], "too loud, but not turned over");
        assert!(waiting.0.is_empty());
    }
}
