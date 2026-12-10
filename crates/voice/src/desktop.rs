//! The computer's screens and windows, captured with WebRTC's own capturer:
//! ScreenCaptureKit on macOS, Windows Graphics Capture or DXGI on Windows,
//! PipeWire or X11 on Linux.
//!
//! On macOS the system's own picker chooses what to share, so [`list`] is
//! empty there and [`DesktopScreen::picker`] is used instead.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};
use libwebrtc::desktop_capturer::{
    CaptureError, CaptureSource, DesktopCaptureSourceType, DesktopCapturer, DesktopCapturerOptions,
    DesktopFrame,
};

use crate::stream::{FrameSink, ScreenSource};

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
    #[cfg(target_os = "macos")]
    options.set_sck_system_picker(true);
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

/// Captures one screen or window at a steady rate.
pub struct DesktopScreen {
    /// `None`: let the system picker choose.
    what: Option<Capturable>,
    fps: u32,
}

impl DesktopScreen {
    pub fn new(what: Capturable, fps: u32) -> Self {
        Self {
            what: Some(what),
            fps,
        }
    }

    /// Whatever the person picks in the system's picker (macOS).
    pub fn picker(fps: u32) -> Self {
        Self { what: None, fps }
    }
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
            .spawn(move || capture(*self, sink, stop, started))
            .context("starting screen capture")?;
        result
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| anyhow!("screen capture didn't start"))??;
        Ok(Box::new(Stop(stopped)))
    }
}

fn capture(
    screen: DesktopScreen,
    sink: FrameSink,
    stopped: Arc<AtomicBool>,
    started: mpsc::Sender<anyhow::Result<()>>,
) {
    let ended = sink.clone();
    let on_frame = move |frame: &DesktopFrame| {
        sink.push_bgra(
            frame.data(),
            frame.stride(),
            frame.width().max(0) as u32,
            frame.height().max(0) as u32,
        )
    };
    let on_end = move || ended.ended("The screen or window can't be captured any more.");
    run(&screen, stopped, started, on_frame, on_end);
}

/// Capture at `screen.fps` until `stopped`, handing over each picture.
fn run(
    screen: &DesktopScreen,
    stopped: Arc<AtomicBool>,
    started: mpsc::Sender<anyhow::Result<()>>,
    mut on_frame: impl FnMut(&DesktopFrame) + Send + 'static,
    on_end: impl FnOnce() + Send + 'static,
) {
    let kind = screen.what.as_ref().map_or(Kind::Screen, |w| w.kind);
    let Some(mut capturer) = DesktopCapturer::new(options(kind)) else {
        let _ = started.send(Err(anyhow!("this computer can't capture its screen")));
        return;
    };
    let source: Option<CaptureSource> = match &screen.what {
        None => None,
        Some(what) => match capturer
            .get_source_list()
            .into_iter()
            .find(|s| s.id() == what.id)
        {
            Some(source) => Some(source),
            None => {
                let _ = started.send(Err(anyhow!("“{}” is gone", what.title)));
                return;
            }
        },
    };
    let stop = stopped.clone();
    let mut on_end = Some(on_end);
    capturer.start_capture(source, move |result| match result {
        Ok(frame) => on_frame(&frame),
        Err(CaptureError::Temporary) => {}
        // A closed window, a cancelled picker, or no permission.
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
    let start = Instant::now();
    for n in 1u32.. {
        if stopped.load(Ordering::Relaxed) {
            return;
        }
        capturer.capture_frame();
        let next = start + interval * n;
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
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
    let screen = DesktopScreen::new(what, fps);
    let (log, stop) = (measured.clone(), stopped.clone());
    let worker = std::thread::spawn(move || {
        let on_frame = move |frame: &DesktopFrame| {
            let mut log = log.lock().unwrap();
            log.frames += 1;
            log.width = frame.width() as u32;
            log.height = frame.height() as u32;
        };
        run(&screen, stop, started, on_frame, || {});
    });
    result
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| anyhow!("screen capture didn't start"))??;
    std::thread::sleep(time);
    stopped.store(true, Ordering::Relaxed);
    let _ = worker.join();
    Ok(*measured.lock().unwrap())
}
