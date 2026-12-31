use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, anyhow};
use wasapi::{AudioClient, Direction, SampleType, StreamMode, WaveFormat};

use crate::RATE;
use crate::sound::Part;

/// Record until `stopped`. `on_sound` gets whatever came in, every 20 ms at
/// the latest, or nothing.
pub fn record(
    part: Part,
    stopped: &AtomicBool,
    on_open: &mut dyn FnMut(),
    on_sound: &mut dyn FnMut(&[i16]),
) -> anyhow::Result<()> {
    // Harmless when this thread did it before.
    let com = wasapi::initialize_mta();
    if com.is_err() {
        return Err(anyhow!("Windows' sound system isn't available ({com:?})"));
    }
    // Each time a process and those it started: only them, or all others.
    let (process, only) = match part {
        Part::Everyone => (std::process::id(), false),
        Part::Process(process) => (process, true),
    };
    let mut client = AudioClient::new_application_loopback_client(process, only)
        .context("this needs Windows 10 version 2004 or newer")?;
    let format = WaveFormat::new(16, 16, SampleType::Int, RATE as usize, 2, None);
    let mode = StreamMode::EventsShared {
        autoconvert: true,
        buffer_duration_hns: 200_000,
    };
    client
        .initialize_client(&format, Direction::Capture, mode, None)
        .context("preparing to record")?;
    let ready = client.set_get_eventhandle()?;
    let recorded = client.get_audiocaptureclient()?;
    client.start_stream().context("starting to record")?;
    on_open();

    let mut bytes = VecDeque::new();
    let mut samples = Vec::new();
    while !stopped.load(Ordering::Relaxed) {
        // Without an event in time there may just be nothing to hear.
        let _ = ready.wait_for_event(20);
        while recorded.get_next_packet_size()?.unwrap_or(0) > 0 {
            recorded.read_from_device_to_deque(&mut bytes)?;
        }
        samples.clear();
        let pairs = bytes.make_contiguous().chunks_exact(2);
        samples.extend(pairs.map(|b| i16::from_le_bytes([b[0], b[1]])));
        bytes.clear();
        on_sound(&samples);
    }
    let _ = client.stop_stream();
    Ok(())
}
