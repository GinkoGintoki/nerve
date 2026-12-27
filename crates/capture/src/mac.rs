//! A screen, window or program on macOS, with its sound, from
//! ScreenCaptureKit. The system's own picker chooses, which also spares the
//! user the "screen recording" permission.
//!
//! The sound is what belongs to the choice: everything the Mac plays for a
//! screen, only that program's sound for a window; never our own.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, ensure};
use screencapturekit::cm::{CMSampleBufferExt, CMSampleBufferSCExt};
use screencapturekit::content_sharing_picker::{
    SCContentSharingPicker, SCContentSharingPickerConfiguration, SCContentSharingPickerMode,
    SCPickerOutcome,
};
use screencapturekit::cv::CVPixelBuffer;
use screencapturekit::prelude::*;
use screencapturekit::stream::delegate_trait::StreamCallbacks;

use crate::blocks::Blocks;

/// How to capture.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// The system scales pictures down to this height.
    pub max_height: u32,
    pub fps: u32,
    pub sound: bool,
}

/// A captured picture: 4 bytes per pixel, B, G, R, A.
pub struct Picture<'a> {
    pub bgra: &'a [u8],
    /// Bytes from one row to the next.
    pub stride: u32,
    pub width: u32,
    pub height: u32,
}

/// Takes [`BLOCK`](crate::BLOCK) samples every 10 ms.
pub type OnSound = Box<dyn FnMut(&[i16]) + Send>;

/// Where everything goes.
pub struct Output {
    /// At most `fps` times a second; a still screen is repeated.
    pub on_picture: Box<dyn FnMut(Picture) + Send>,
    pub on_sound: OnSound,
    /// It's over by itself (window closed, nothing picked), and why.
    pub on_end: Box<dyn FnOnce(&str) + Send>,
}

/// Capturing (or still choosing what), until dropped.
pub struct Capture(Arc<AtomicBool>);

impl Drop for Capture {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Something to capture, and how many pixels it has.
struct Choice {
    filter: SCContentFilter,
    size: (f64, f64),
}

enum Event {
    Chosen(Choice),
    Picture(CVPixelBuffer, Option<(f64, f64)>),
    Ended(String),
}

/// Show the system's picker and capture what is chosen there.
pub fn pick(options: Options, output: Output) -> anyhow::Result<Capture> {
    ensure!(
        SCContentSharingPicker::is_available(),
        "this needs macOS 14 or newer"
    );
    let mut picker = SCContentSharingPickerConfiguration::new()?;
    picker.set_allowed_picker_modes(&[
        SCContentSharingPickerMode::SingleDisplay,
        SCContentSharingPickerMode::SingleWindow,
        SCContentSharingPickerMode::SingleApplication,
    ]);
    let (events, capture) = start(options, output)?;
    SCContentSharingPicker::show(&picker, move |outcome| {
        let _ = events.send(match outcome {
            SCPickerOutcome::Picked(picked) => {
                let (width, height) = picked.pixel_size();
                Event::Chosen(Choice {
                    filter: picked.filter(),
                    size: (width as f64, height as f64),
                })
            }
            SCPickerOutcome::Cancelled => Event::Ended("Nothing was chosen.".into()),
            SCPickerOutcome::Error(err) => Event::Ended(format!("macOS can't share now: {err}")),
        });
    });
    Ok(capture)
}

/// Capture the first screen without asking (for checks). macOS wants the
/// "screen recording" permission for this.
pub fn first_screen(options: Options, output: Output) -> anyhow::Result<Capture> {
    let content = SCShareableContent::get()?;
    let display = content.displays().into_iter().next().context("no screen")?;
    let filter = SCContentFilter::create()
        .with_display(&display)
        .with_excluding_windows(&[])
        .build()?;
    let size = (display.width() as f64, display.height() as f64);
    let (events, capture) = start(options, output)?;
    let _ = events.send(Event::Chosen(Choice { filter, size }));
    Ok(capture)
}

fn start(options: Options, output: Output) -> anyhow::Result<(mpsc::Sender<Event>, Capture)> {
    let stopped = Arc::new(AtomicBool::new(false));
    let capture = Capture(stopped.clone());
    let (events, received) = mpsc::channel();
    let sender = events.clone();
    std::thread::Builder::new()
        .name("nerve-screen".into())
        .spawn(move || {
            let Output {
                mut on_picture,
                on_sound,
                on_end,
            } = output;
            let result = run(
                options,
                &stopped,
                sender,
                received,
                &mut on_picture,
                on_sound,
            );
            if let Err(why) = result
                && !stopped.load(Ordering::Relaxed)
            {
                on_end(&format!("{why:#}"));
            }
        })
        .context("starting screen capture")?;
    Ok((events, capture))
}

/// Capture until `stopped`; an error says why it ended by itself.
fn run(
    options: Options,
    stopped: &AtomicBool,
    events: mpsc::Sender<Event>,
    received: mpsc::Receiver<Event>,
    on_picture: &mut dyn FnMut(Picture),
    on_sound: OnSound,
) -> anyhow::Result<()> {
    let choice = loop {
        if stopped.load(Ordering::Relaxed) {
            return Ok(());
        }
        match received.recv_timeout(Duration::from_millis(100)) {
            Ok(Event::Chosen(choice)) => break choice,
            Ok(Event::Ended(why)) => return Err(anyhow!(why)),
            Ok(Event::Picture(..)) | Err(_) => {}
        }
    };
    // The system's sound and picture threads deliver here; sound goes
    // straight on, pictures take the way through `received`.
    let blocks = Arc::new(Mutex::new(Blocks::new(Instant::now(), on_sound)));
    let mut source = choice.size;
    let stream = open(&choice.filter, source, options, events, blocks.clone())?;
    stream.start_capture()?;
    log::info!("capturing {}x{}", source.0, source.1);

    // Screens that don't change deliver nothing, but whoever starts
    // watching needs a picture: repeat the last one.
    let repeat_after = Duration::from_secs(3) / (options.fps.max(1) * 2);
    let mut last: Option<CVPixelBuffer> = None;
    let mut resized = Instant::now();
    while !stopped.load(Ordering::Relaxed) {
        let mut next = received.recv_timeout(repeat_after).ok();
        while let Some(event) = next {
            match event {
                Event::Picture(picture, size) => {
                    last = Some(picture);
                    // A window changed its size: without this it would be
                    // squeezed into the old one.
                    if let Some(size) = size
                        && changed(size, source)
                        && resized.elapsed() > Duration::from_millis(500)
                    {
                        log::info!("capturing {}x{} now", size.0, size.1);
                        (source, resized) = (size, Instant::now());
                        stream.update_configuration(&configuration(source, options))?;
                    }
                }
                Event::Ended(why) => return Err(anyhow!(why)),
                Event::Chosen(_) => {}
            }
            next = received.try_recv().ok();
        }
        if options.sound {
            blocks.lock().unwrap().quiet(Instant::now());
        }
        if let Some(picture) = &last {
            show(picture, on_picture);
        }
    }
    let _ = stream.stop_capture();
    Ok(())
}

fn changed(a: (f64, f64), b: (f64, f64)) -> bool {
    (a.0 - b.0).abs() > 2.0 || (a.1 - b.1).abs() > 2.0
}

/// `size` scaled down to at most `max_height`, keeping its shape, in even
/// numbers (which video needs).
fn scaled(size: (f64, f64), max_height: u32) -> (u32, u32) {
    let scale = (max_height as f64 / size.1.max(1.0)).min(1.0);
    let even = |n: f64| ((n * scale / 2.0 + 1e-6) as u32 * 2).max(2);
    (even(size.0), even(size.1))
}

fn configuration(source: (f64, f64), options: Options) -> SCStreamConfiguration {
    let (width, height) = scaled(source, options.max_height);
    SCStreamConfiguration::new()
        .with_width(width)
        .with_height(height)
        .with_scales_to_fit(true)
        .with_pixel_format(PixelFormat::BGRA)
        .with_minimum_frame_interval(&CMTime::new(1, options.fps as i32))
        .with_queue_depth(6)
        .with_shows_cursor(true)
        .with_captures_audio(options.sound)
        .with_excludes_current_process_audio(true)
        .with_sample_rate(crate::RATE as i32)
        .with_channel_count(2)
}

fn open<F: FnMut(&[i16]) + Send + 'static>(
    filter: &SCContentFilter,
    source: (f64, f64),
    options: Options,
    events: mpsc::Sender<Event>,
    blocks: Arc<Mutex<Blocks<F>>>,
) -> anyhow::Result<SCStream> {
    let ended = events.clone();
    let on_stop = StreamCallbacks::new().on_error(move |err| {
        log::info!("screen capture ended: {err}");
        let why = "The screen or window can't be captured any more.";
        let _ = ended.send(Event::Ended(why.into()));
    });
    let mut stream = SCStream::new_with_delegate(filter, &configuration(source, options), on_stop)?;
    stream.add_output_handler(
        move |sample: CMSampleBuffer, _| {
            // Nothing new on the screen comes as a sample without a picture.
            if let Some(picture) = sample.pixel_buffer() {
                let _ = events.send(Event::Picture(picture, source_size(&sample)));
            }
        },
        SCStreamOutputType::Screen,
    )?;
    if options.sound {
        stream.add_output_handler(
            move |sample: CMSampleBuffer, _| {
                if let Some(sound) = stereo(&sample) {
                    blocks.lock().unwrap().push(&sound, Instant::now());
                }
            },
            SCStreamOutputType::Audio,
        )?;
    }
    Ok(stream)
}

/// How many pixels the captured thing has at the moment.
fn source_size(sample: &CMSampleBuffer) -> Option<(f64, f64)> {
    let rect = sample.content_rect()?;
    let scale = sample.scale_factor()? / sample.content_scale().filter(|s| *s > 0.0)?;
    let size = (rect.size.width * scale, rect.size.height * scale);
    (size.0 >= 2.0 && size.1 >= 2.0).then_some(size)
}

#[allow(unsafe_code)]
fn show(picture: &CVPixelBuffer, on_picture: &mut dyn FnMut(Picture)) {
    let Ok(locked) = picture.lock_read_only() else {
        return;
    };
    // SAFETY: the buffer stays locked for reading while the slice is in use,
    // and the system doesn't write to buffers it handed over.
    let Some(bgra) = (unsafe { locked.as_slice() }) else {
        return;
    };
    on_picture(Picture {
        bgra,
        stride: locked.bytes_per_row() as u32,
        width: locked.width() as u32,
        height: locked.height() as u32,
    });
}

/// The sample's sound as interleaved left/right pairs.
fn stereo(sample: &CMSampleBuffer) -> Option<Vec<i16>> {
    let format = sample.format_description()?;
    let float = format.audio_is_float();
    let list = sample.audio_buffer_list().ok()?;
    let buffers: Vec<Vec<f32>> = (0..list.num_buffers())
        .filter_map(|n| list.get(n))
        .map(|b| floats(b.data(), float))
        .collect();
    Some(interleaved(&buffers))
}

fn floats(bytes: &[u8], float: bool) -> Vec<f32> {
    if float {
        let samples = bytes.chunks_exact(4);
        samples
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect()
    } else {
        let samples = bytes.chunks_exact(2);
        samples
            .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32_768.0)
            .collect()
    }
}

/// We ask for two channels: they come one after the other (a buffer each,
/// the usual case) or already interleaved in one.
fn interleaved(buffers: &[Vec<f32>]) -> Vec<i16> {
    let to_i16 = |s: f32| (s.clamp(-1.0, 1.0) * 32_767.0) as i16;
    match buffers {
        [] => Vec::new(),
        [one] => one.iter().map(|s| to_i16(*s)).collect(),
        [left, right, ..] => left
            .iter()
            .zip(right)
            .flat_map(|(l, r)| [to_i16(*l), to_i16(*r)])
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_keep_their_shape_and_never_grow() {
        assert_eq!(scaled((3456.0, 2234.0), 1080), (1670, 1080));
        assert_eq!(scaled((1920.0, 1080.0), 1080), (1920, 1080));
        assert_eq!(scaled((801.0, 601.0), 720), (800, 600));
        assert_eq!(scaled((1.0, 1.0), 720), (2, 2));
    }

    #[test]
    fn sound_comes_out_as_left_right_pairs() {
        let sides = [vec![0.5, -0.5], vec![1.0, 2.0]];
        assert_eq!(interleaved(&sides), [16_383, 32_767, -16_383, 32_767]);
        let one = [vec![0.5, 1.0, -0.5, 0.0]];
        assert_eq!(interleaved(&one), [16_383, 32_767, -16_383, 0]);
    }
}
