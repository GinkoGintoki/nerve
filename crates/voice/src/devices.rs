//! The microphone and speakers, or stand-ins for them in tests.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};

use crate::mixer::Mixer;
use crate::{FRAME, RATE};

/// What the processing thread receives.
pub enum Block {
    /// Recorded sound as the microphone delivers it.
    Mic {
        samples: Vec<i16>,
        channels: u32,
        rate: u32,
    },
    /// 10 ms the speakers are about to play (mono 48 kHz), so echo
    /// cancellation knows what to remove from the microphone.
    Played(Vec<i16>),
    /// Something is wrong with a device, in words for the user.
    Problem(String),
}

/// Where the speakers get their sound.
pub struct Playback {
    pub mixer: Mutex<Mixer>,
    blocks: mpsc::Sender<Block>,
    /// Played sound not yet filling a whole 10 ms frame.
    partial: Mutex<Vec<i16>>,
}

impl Playback {
    pub fn new(blocks: mpsc::Sender<Block>) -> Self {
        Self {
            mixer: Mutex::default(),
            blocks,
            partial: Mutex::default(),
        }
    }

    /// The next `out.len() / 2` frames (interleaved stereo, 48 kHz).
    pub fn fill_stereo(&self, out: &mut [f32]) {
        self.mixer.lock().unwrap().mix_stereo(out);
        let mut partial = self.partial.lock().unwrap();
        // The echo canceller listens to both sides at once.
        partial.extend(
            out.chunks_exact(2)
                .map(|pair| ((pair[0] + pair[1]) * 0.5 * 32_767.0) as i16),
        );
        while partial.len() >= FRAME {
            let frame = partial.drain(..FRAME).collect();
            let _ = self.blocks.send(Block::Played(frame));
        }
    }

    /// The next `out.len()` samples (mono 48 kHz), both sides averaged.
    pub fn fill(&self, out: &mut [f32]) {
        let mut stereo = vec![0.0; out.len() * 2];
        self.fill_stereo(&mut stereo);
        for (o, pair) in out.iter_mut().zip(stereo.chunks_exact(2)) {
            *o = (pair[0] + pair[1]) / 2.0;
        }
    }
}

/// Anything that can record and play. The returned guard stops it when dropped.
pub trait AudioIo: Send {
    fn start(
        self: Box<Self>,
        blocks: mpsc::Sender<Block>,
        playback: Arc<Playback>,
    ) -> Box<dyn Send>;
}

/// The system's default microphone and speakers. Follows the user switching
/// devices, and reopens them after unplugging.
pub struct SystemDevices;

impl AudioIo for SystemDevices {
    fn start(
        self: Box<Self>,
        blocks: mpsc::Sender<Block>,
        playback: Arc<Playback>,
    ) -> Box<dyn Send> {
        let (stop, stopped) = mpsc::channel::<()>();
        // Sound streams must stay on the thread that opened them.
        std::thread::Builder::new()
            .name("nerve-devices".into())
            .spawn(move || run_devices(&blocks, &playback, &stopped))
            .expect("start a thread");
        Box::new(stop)
    }
}

/// One open stream, with what is needed to notice that it should be reopened.
struct Open {
    device: Option<cpal::DeviceId>,
    failed: Arc<AtomicBool>,
    _stream: cpal::Stream,
}

fn run_devices(
    blocks: &mpsc::Sender<Block>,
    playback: &Arc<Playback>,
    stopped: &mpsc::Receiver<()>,
) {
    let host = cpal::default_host();
    let mut mic = Slot::new("microphone");
    let mut speakers = Slot::new("speakers");
    loop {
        speakers.refresh(host.default_output_device(), blocks, |device, failed| {
            open_speakers(device, playback.clone(), failed)
        });
        mic.refresh(host.default_input_device(), blocks, |device, failed| {
            open_mic(device, blocks.clone(), failed)
        });
        match stopped.recv_timeout(Duration::from_secs(1)) {
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            _ => return,
        }
    }
}

struct Slot {
    name: &'static str,
    open: Option<Open>,
    /// Tell the user once per problem, not every second.
    reported: bool,
}

impl Slot {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            open: None,
            reported: false,
        }
    }

    fn refresh(
        &mut self,
        device: Option<cpal::Device>,
        blocks: &mpsc::Sender<Block>,
        open: impl FnOnce(&cpal::Device, Arc<AtomicBool>) -> anyhow::Result<cpal::Stream>,
    ) {
        let id = device.as_ref().and_then(|d| d.id().ok());
        let keep = device.is_some()
            && self
                .open
                .as_ref()
                .is_some_and(|o| o.device == id && !o.failed.load(Ordering::Relaxed));
        if keep {
            return;
        }
        self.open = None; // close the old one before opening another
        let failed = Arc::new(AtomicBool::new(false));
        let result = device
            .ok_or_else(|| anyhow::anyhow!("none found"))
            .and_then(|d| open(&d, failed.clone()));
        match result {
            Ok(stream) => {
                log::info!("{} open: {id:?}", self.name);
                self.reported = false;
                self.open = Some(Open {
                    device: id,
                    failed,
                    _stream: stream,
                });
            }
            Err(err) => {
                if !std::mem::replace(&mut self.reported, true) {
                    let problem = format!("Can't use the {}: {err:#}", self.name);
                    log::warn!("{problem}");
                    let _ = blocks.send(Block::Problem(problem));
                }
            }
        }
    }
}

fn on_error(name: &'static str, failed: Arc<AtomicBool>) -> impl FnMut(cpal::Error) {
    move |err| {
        // Short glitches are reported here too; only reopen when it's gone.
        if matches!(
            err.kind(),
            cpal::ErrorKind::DeviceNotAvailable | cpal::ErrorKind::StreamInvalidated
        ) {
            failed.store(true, Ordering::Relaxed);
        }
        log::warn!("{name}: {err}");
    }
}

pub(crate) fn open_speakers(
    device: &cpal::Device,
    playback: Arc<Playback>,
    failed: Arc<AtomicBool>,
) -> anyhow::Result<cpal::Stream> {
    let config = cpal::StreamConfig {
        channels: 2,
        sample_rate: RATE,
        buffer_size: cpal::BufferSize::Default,
    };
    let stream = device.build_output_stream::<f32, _, _>(
        config,
        move |out, _| playback.fill_stereo(out),
        on_error("speakers", failed),
        None,
    )?;
    stream.play()?;
    Ok(stream)
}

fn open_mic(
    device: &cpal::Device,
    blocks: mpsc::Sender<Block>,
    failed: Arc<AtomicBool>,
) -> anyhow::Result<cpal::Stream> {
    let config = device.default_input_config()?;
    let stream = match config.sample_format() {
        SampleFormat::F32 => mic_stream::<f32>(device, config.config(), blocks, failed),
        SampleFormat::I16 => mic_stream::<i16>(device, config.config(), blocks, failed),
        SampleFormat::I32 => mic_stream::<i32>(device, config.config(), blocks, failed),
        SampleFormat::U16 => mic_stream::<u16>(device, config.config(), blocks, failed),
        SampleFormat::U8 => mic_stream::<u8>(device, config.config(), blocks, failed),
        other => anyhow::bail!("unsupported sound format {other}"),
    }?;
    stream.play()?;
    Ok(stream)
}

fn mic_stream<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    blocks: mpsc::Sender<Block>,
    failed: Arc<AtomicBool>,
) -> anyhow::Result<cpal::Stream>
where
    T: SizedSample,
    i16: FromSample<T>,
{
    let (channels, rate) = (config.channels as u32, config.sample_rate);
    Ok(device.build_input_stream::<T, _, _>(
        config,
        move |data, _| {
            let samples = data.iter().map(|s| i16::from_sample(*s)).collect();
            let _ = blocks.send(Block::Mic {
                samples,
                channels,
                rate,
            });
        },
        on_error("microphone", failed),
        None,
    )?)
}
