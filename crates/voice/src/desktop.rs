//! The computer's screens and windows, and what it plays.
//!
//! Windows and Linux: pictures come from WebRTC's own capturer (Windows
//! Graphics Capture or DXGI, PipeWire or X11), sound from nerve-capture.
//! macOS: both come from nerve-capture, and the system's own picker chooses
//! what to share, so [`list`] is empty there.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};
use libwebrtc::desktop_capturer::{
    CaptureError, DesktopCaptureSourceType, DesktopCapturer, DesktopCapturerOptions, DesktopFrame,
};

use crate::stream::{FrameSink, Quality, ScreenSource, SoundSink, SoundSource};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Screen,
    Window,
}

/// A screen or window that can be shared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capturable {
    pub kind: Kind,
    pub id: u64,
    pub title: String,
}

/// Whether the system shows its own picker (macOS) instead of [`list`].
pub const SYSTEM_PICKER: bool = cfg!(target_os = "macos");

fn options(kind: Kind) -> DesktopCapturerOptions {
    let source = match kind {
        Kind::Screen => DesktopCaptureSourceType::Screen,
        Kind::Window => DesktopCaptureSourceType::Window,
    };
    let mut options = DesktopCapturerOptions::new(source);
    options.set_include_cursor(true);
    options
}

/// Everything that can be shared right now: screens first, then windows.
pub fn list() -> Vec<Capturable> {
    if SYSTEM_PICKER {
        return Vec::new();
    }
    let mut all = Vec::new();
    for kind in [Kind::Screen, Kind::Window] {
        let Some(capturer) = DesktopCapturer::new(options(kind)) else {
            continue;
        };
        for (n, source) in capturer.get_source_list().into_iter().enumerate() {
            let title = source.title();
            let title = match kind {
                Kind::Screen if title.trim().is_empty() => format!("Screen {}", n + 1),
                Kind::Window if title.trim().is_empty() => continue,
                _ => title,
            };
            all.push(Capturable {
                kind,
                id: source.id(),
                title,
            });
        }
    }
    all
}

/// A picture and, if asked for, its sound.
pub type Captured = (Box<dyn ScreenSource>, Option<Box<dyn SoundSource>>);

/// Capture `what`, and everything the computer plays except Nerve.
pub fn capture(what: Capturable, quality: Quality, sound: bool) -> Captured {
    let fps = quality.fps;
    let sound = sound.then(|| Box::new(ComputerSound) as Box<dyn SoundSource>);
    (Box::new(DesktopScreen { what, fps }), sound)
}

/// Capture what the person picks in the system's picker, with the sound that
/// belongs to it: a window comes with its program's sound only.
#[cfg(target_os = "macos")]
pub fn pick(quality: Quality, sound: bool) -> Captured {
    picked::sources(quality, sound)
}

/// Other systems have no picker of their own; see [`list`].
#[cfg(not(target_os = "macos"))]
pub fn pick(_quality: Quality, _sound: bool) -> Captured {
    unreachable!("only with SYSTEM_PICKER")
}

/// Everything the computer plays, except Nerve.
struct ComputerSound;

impl SoundSource for ComputerSound {
    fn start(self: Box<Self>, sink: SoundSink) -> anyhow::Result<Box<dyn Send>> {
        let recording = nerve_capture::sound::record(move |block| sink.push(block))?;
        Ok(Box::new(recording))
    }
}

#[cfg(target_os = "macos")]
mod picked {
    use std::sync::{Arc, Mutex};

    use nerve_capture::mac::{self, Options, Output};

    use super::Captured;
    use crate::stream::{FrameSink, Quality, ScreenSource, SoundSink, SoundSource};

    /// Picture and sound arrive together, but are asked for one by one: the
    /// screen starts first, and its sound goes here once there's a taker.
    type SoundTaker = Arc<Mutex<Option<SoundSink>>>;

    struct Screen {
        options: Options,
        sound: SoundTaker,
    }

    struct Sound(SoundTaker);

    pub fn sources(quality: Quality, sound: bool) -> Captured {
        let taker = SoundTaker::default();
        let options = Options {
            max_height: quality.max_height,
            fps: quality.fps,
            sound,
        };
        let screen = Screen {
            options,
            sound: taker.clone(),
        };
        let sound = sound.then(|| Box::new(Sound(taker)) as Box<dyn SoundSource>);
        (Box::new(screen), sound)
    }

    impl ScreenSource for Screen {
        fn start(self: Box<Self>, sink: FrameSink) -> anyhow::Result<Box<dyn Send>> {
            let Screen { options, sound } = *self;
            let ended = sink.clone();
            let output = Output {
                on_picture: Box::new(move |p| sink.push_bgra(p.bgra, p.stride, p.width, p.height)),
                on_sound: Box::new(move |block| {
                    if let Some(sink) = &*sound.lock().unwrap() {
                        sink.push(block);
                    }
                }),
                on_end: Box::new(move |why| ended.ended(why)),
            };
            Ok(Box::new(mac::pick(options, output)?))
        }
    }

    impl SoundSource for Sound {
        fn start(self: Box<Self>, sink: SoundSink) -> anyhow::Result<Box<dyn Send>> {
            *self.0.lock().unwrap() = Some(sink);
            Ok(Box::new(()))
        }
    }
}

/// How often to see whether a window that nobody watches is still there.
const LOOK_EVERY: Duration = Duration::from_secs(1);

/// Captures one screen or window at a steady rate.
struct DesktopScreen {
    what: Capturable,
    fps: u32,
}

struct Stop(Arc<AtomicBool>);

impl Drop for Stop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl ScreenSource for DesktopScreen {
    fn start(self: Box<Self>, sink: FrameSink) -> anyhow::Result<Box<dyn Send>> {
        let stopped = Arc::new(AtomicBool::new(false));
        let (started, result) = mpsc::channel();
        let stop = stopped.clone();
        // A capturer stays on the thread that made it.
        std::thread::Builder::new()
            .name("nerve-screen".into())
            .spawn(move || send_frames(*self, sink, stop, started))
            .context("starting screen capture")?;
        result
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| anyhow!("screen capture didn't start"))??;
        Ok(Box::new(Stop(stopped)))
    }
}

fn send_frames(
    screen: DesktopScreen,
    sink: FrameSink,
    stopped: Arc<AtomicBool>,
    started: mpsc::Sender<anyhow::Result<()>>,
) {
    let (ended, wants) = (sink.clone(), sink.clone());
    let on_frame = move |frame: &DesktopFrame| {
        sink.push_bgra(
            frame.data(),
            frame.stride(),
            frame.width().max(0) as u32,
            frame.height().max(0) as u32,
        )
    };
    let on_end = move || ended.ended("The screen or window can't be captured any more.");
    let wanted = move || wants.wants_pictures();
    run(&screen, stopped, started, wanted, on_frame, on_end);
}

/// Capture at `screen.fps` until `stopped`, handing over each picture. While
/// they aren't `wanted`, only look now and then whether that still works.
fn run(
    screen: &DesktopScreen,
    stopped: Arc<AtomicBool>,
    started: mpsc::Sender<anyhow::Result<()>>,
    wanted: impl Fn() -> bool,
    mut on_frame: impl FnMut(&DesktopFrame) + Send + 'static,
    on_end: impl FnOnce() + Send + 'static,
) {
    let what = &screen.what;
    let Some(mut capturer) = DesktopCapturer::new(options(what.kind)) else {
        let _ = started.send(Err(anyhow!("this computer can't capture its screen")));
        return;
    };
    let sources = capturer.get_source_list();
    let Some(source) = sources.into_iter().find(|s| s.id() == what.id) else {
        let _ = started.send(Err(anyhow!("“{}” is gone", what.title)));
        return;
    };
    let stop = stopped.clone();
    let mut on_end = Some(on_end);
    capturer.start_capture(Some(source), move |result| match result {
        Ok(frame) => on_frame(&frame),
        Err(CaptureError::Temporary) => {}
        // A closed window, or no permission.
        Err(CaptureError::Permanent) => {
            if !stop.swap(true, Ordering::Relaxed)
                && let Some(on_end) = on_end.take()
            {
                on_end();
            }
        }
    });
    let _ = started.send(Ok(()));

    let interval = Duration::from_secs(1) / screen.fps.max(1);
    let mut due = Instant::now();
    let mut captured = None;
    while !stopped.load(Ordering::Relaxed) {
        let just_looked = captured.is_some_and(|at: Instant| at.elapsed() < LOOK_EVERY);
        if wanted() || !just_looked {
            capturer.capture_frame();
            captured = Some(Instant::now());
        }
        let now = Instant::now();
        due = next_due(due, interval, now);
        std::thread::sleep(due.saturating_duration_since(now));
    }
}

/// When to take the picture after the one that was `due`. A computer that was
/// too busy for a while leaves pictures out: made up for later, they'd come
/// faster than anyone asked for. Only the last one may still be late.
fn next_due(due: Instant, interval: Duration, now: Instant) -> Instant {
    let next = due + interval;
    match now.checked_sub(interval) {
        Some(earliest) => next.max(earliest),
        None => next,
    }
}

/// What capturing for a while gave: for checking capture on a computer.
#[derive(Debug, Default, Clone, Copy)]
pub struct Measured {
    pub frames: u32,
    pub width: u32,
    pub height: u32,
}

/// Capture `what` at `fps` for `time`, without sending anything.
pub fn measure(what: Capturable, fps: u32, time: Duration) -> anyhow::Result<Measured> {
    let measured = Arc::new(std::sync::Mutex::new(Measured::default()));
    let stopped = Arc::new(AtomicBool::new(false));
    let (started, result) = mpsc::channel();
    let screen = DesktopScreen { what, fps };
    let (log, stop) = (measured.clone(), stopped.clone());
    let worker = std::thread::spawn(move || {
        let on_frame = move |frame: &DesktopFrame| {
            let mut log = log.lock().unwrap();
            log.frames += 1;
            log.width = frame.width() as u32;
            log.height = frame.height() as u32;
        };
        run(&screen, stop, started, || true, on_frame, || {});
    });
    result
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| anyhow!("screen capture didn't start"))??;
    std::thread::sleep(time);
    stopped.store(true, Ordering::Relaxed);
    let _ = worker.join();
    Ok(*measured.lock().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How many pictures are taken in each second, if `takes(second)` is how
    /// long one takes.
    fn pictures(seconds: usize, takes: impl Fn(usize) -> Duration) -> Vec<u32> {
        let start = Instant::now();
        let (mut now, mut due) = (start, start);
        let mut taken = vec![0; seconds];
        while let Some(count) = taken.get_mut((now - start).as_secs() as usize) {
            *count += 1;
            now += takes((now - start).as_secs() as usize);
            due = next_due(due, Duration::from_secs(1) / 60, now);
            now = now.max(due);
        }
        taken
    }

    #[test]
    fn a_busy_computer_never_sends_more_pictures_later() {
        let ms = Duration::from_millis;
        // One more where a second begins, and one that was still late.
        let all_come = |taken: &[u32]| taken.iter().all(|n| (60..=62).contains(n));
        let taken = pictures(3, |_| ms(5));
        assert!(all_come(&taken), "{taken:?}");
        // Two seconds at 25 a second, then there's time again.
        let taken = pictures(6, |second| if second < 2 { ms(40) } else { ms(5) });
        assert_eq!(taken[..2], [25, 25]);
        assert!(all_come(&taken[2..]), "{taken:?}");
    }
}
