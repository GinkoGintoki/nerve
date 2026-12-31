//! The computer's screens and windows, and what it plays.
//!
//! Windows and Linux: pictures come from WebRTC's own capturer (Windows
//! Graphics Capture, else DXGI and GDI; PipeWire or X11), sound from
//! nerve-capture.
//! macOS: both come from nerve-capture, and the system's own picker chooses
//! what to share, so [`list`] is empty there.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};
use libwebrtc::desktop_capturer::{
    CaptureError, DesktopCaptureSourceType, DesktopCapturer, DesktopCapturerOptions, DesktopFrame,
};
use nerve_capture::screen;
use nerve_capture::sound::{self, Whose};

use crate::stream::{FrameSink, Quality, ScreenSource, SoundSink, SoundSource, Wanted};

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

/// Whether a shared window comes with its program's sound only, and not with
/// everything the computer plays.
pub const WINDOW_SOUND_ALONE: bool = SYSTEM_PICKER || sound::ALONE;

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
    // On a thread prepared like the one that captures: how it's prepared
    // decides which windows WebRTC knows.
    std::thread::scope(|threads| {
        let listing = threads.spawn(|| {
            screen::prepare_thread();
            list_here()
        });
        listing.join().unwrap_or_default()
    })
}

fn list_here() -> Vec<Capturable> {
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

/// Capture `what` and its sound: for a screen everything the computer plays
/// except Nerve, for a window what its program plays ([`WINDOW_SOUND_ALONE`]).
pub fn capture(what: Capturable, quality: Quality, sound: bool) -> Captured {
    let fps = quality.fps;
    let whose = match what.kind {
        Kind::Screen => Whose::Everyone,
        Kind::Window => Whose::Window(what.id),
    };
    let sound = sound.then(|| Box::new(ComputerSound(whose)) as Box<dyn SoundSource>);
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

/// What the computer plays, or one of its programs.
struct ComputerSound(Whose);

impl SoundSource for ComputerSound {
    fn start(self: Box<Self>, sink: SoundSink) -> anyhow::Result<Box<dyn Send>> {
        let recording = sound::record(self.0, move |block| sink.push(block))?;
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

/// How often to see whether a window is still there.
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// How long a window that's still open may give no picture. WebRTC gives up
/// at once when a busy computer is late with the first one.
const GIVE_UP: Duration = Duration::from_secs(10);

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
    let wanted = move || wants.wanted();
    run(&screen, stopped, started, wanted, on_frame, on_end);
}

/// Capture at `screen.fps` until `stopped`, handing over each picture. While
/// nobody wants them, only look now and then whether that still works.
/// `on_end` if it stops by itself. Returns how long one took on average,
/// without the first: that one takes a while.
fn run(
    screen: &DesktopScreen,
    stopped: Arc<AtomicBool>,
    started: mpsc::Sender<anyhow::Result<()>>,
    wanted: impl Fn() -> Wanted,
    mut on_frame: impl FnMut(&DesktopFrame) + Send + 'static,
    on_end: impl FnOnce(),
) -> Duration {
    let what = &screen.what;
    screen::prepare_thread();
    let Some(mut capturer) = DesktopCapturer::new(options(what.kind)) else {
        let _ = started.send(Err(anyhow!("this computer can't capture its screen")));
        return Duration::ZERO;
    };
    let sources = capturer.get_source_list();
    let Some(source) = sources.into_iter().find(|s| s.id() == what.id) else {
        let _ = started.send(Err(anyhow!("“{}” is gone", what.title)));
        return Duration::ZERO;
    };
    let failed = Arc::new(AtomicBool::new(false));
    let has_failed = failed.clone();
    capturer.start_capture(Some(source), move |result| match result {
        Ok(frame) => on_frame(&frame),
        Err(CaptureError::Temporary) => {}
        Err(CaptureError::Permanent) => has_failed.store(true, Ordering::Relaxed),
    });
    let _ = started.send(Ok(()));

    let interval = Duration::from_secs(1) / screen.fps.max(1);
    let mut due = Instant::now();
    let mut captured = None;
    let mut health = Health::default();
    let mut pace = Pace::new(screen.fps);
    let (mut times, mut total) = (0, Duration::ZERO);
    while !stopped.load(Ordering::Relaxed) {
        let just_looked = captured.is_some_and(|at: Instant| at.elapsed() < LOOK_EVERY);
        let wanted = wanted();
        if wanted != Wanted::ForNobody || !just_looked {
            let begin = Instant::now();
            capturer.capture_frame();
            let took = begin.elapsed();
            if captured.is_some() {
                (times, total) = (times + 1, total + took);
            } else if let Some(modern) = screen::is_modern() {
                let way = if modern { "modern" } else { "old" };
                log::info!("capturing the {way} way");
            }
            captured = Some(begin + took);
            let failed = failed.swap(false, Ordering::Relaxed);
            if health.has_ended(failed, begin, || is_open(what)) {
                if !stopped.swap(true, Ordering::Relaxed) {
                    on_end();
                }
                break;
            }
            // For yourself alone, it's meant to take only a few.
            if wanted == Wanted::ForViewers
                && let Some(slow) = pace.took(begin, took)
            {
                log::info!("{slow}");
            }
        }
        let now = Instant::now();
        due = next_due(due, interval, now);
        std::thread::sleep(due.saturating_duration_since(now));
    }
    total / times.max(1)
}

/// Whether a window or screen is still there, where the system tells.
fn is_open(what: &Capturable) -> Option<bool> {
    match what.kind {
        Kind::Window => screen::window_exists(what.id),
        // Pulling out a monitor's cable: it just fails for good.
        Kind::Screen => cfg!(windows).then_some(true),
    }
}

/// Tells a window that was closed from one that's only late.
#[derive(Default)]
struct Health {
    looked: Option<Instant>,
    failing: Option<Instant>,
}

impl Health {
    /// After each attempt at a picture. `is_open` is asked now and then even
    /// if all is well: WebRTC repeats the last picture of a closed window.
    fn has_ended(
        &mut self,
        failed: bool,
        now: Instant,
        is_open: impl Fn() -> Option<bool>,
    ) -> bool {
        let since = |at: Option<Instant>| at.map(|at| now.saturating_duration_since(at));
        if !failed {
            self.failing = None;
            if since(self.looked).is_some_and(|ago| ago < LOOK_EVERY) {
                return false;
            }
            self.looked = Some(now);
            return is_open() == Some(false);
        }
        self.failing.get_or_insert(now);
        // Who can't tell must take WebRTC's word for it.
        is_open() != Some(true) || since(self.failing) > Some(GIVE_UP)
    }
}

/// Notices when a computer can't keep up, for the log.
struct Pace {
    fps: u32,
    since: Option<Instant>,
    took: Vec<Duration>,
}

impl Pace {
    const LOOK_AT: Duration = Duration::from_secs(2);

    fn new(fps: u32) -> Self {
        let (since, took) = (None, Vec::new());
        Self { fps, since, took }
    }

    /// A picture was begun and took this long. Every two seconds: what to
    /// complain about, if anything.
    fn took(&mut self, begin: Instant, took: Duration) -> Option<String> {
        let since = *self.since.get_or_insert(begin);
        let passed = begin.saturating_duration_since(since);
        if passed < Self::LOOK_AT {
            self.took.push(took);
            return None;
        }
        let mut all = std::mem::replace(&mut self.took, vec![took]);
        self.since = Some(begin);
        let fps = all.len() as f64 / passed.as_secs_f64();
        // Nobody watched for a while: that says nothing.
        if fps > self.fps as f64 * 0.9 || passed > Self::LOOK_AT * 2 {
            return None;
        }
        all.sort();
        let ms = |time: Duration| time.as_secs_f64() * 1e3;
        let way = match screen::is_modern() {
            Some(false) => ", the old way",
            _ => "",
        };
        Some(format!(
            "capture is slow: {fps:.0} of {} pictures a second{way}, one takes {:.0} ms, worst {:.0}",
            self.fps,
            ms(all[all.len() / 2]),
            ms(all[all.len() - 1]),
        ))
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
    /// From the first picture on.
    pub fps: f64,
    pub width: u32,
    pub height: u32,
    /// How long one picture takes, on average.
    pub took: Duration,
    /// See [`screen::is_modern`].
    pub modern: Option<bool>,
    /// It stopped by itself, this long after the start.
    pub ended: Option<Duration>,
}

/// Capture `what` at `fps` for `time` or until it's gone, without sending
/// anything. `look` gets each picture.
pub fn measure(
    what: Capturable,
    fps: u32,
    time: Duration,
    mut look: impl FnMut(&DesktopFrame) + Send + 'static,
) -> anyhow::Result<Measured> {
    let measured = Arc::new(std::sync::Mutex::new(Measured::default()));
    let stopped = Arc::new(AtomicBool::new(false));
    let (started, result) = mpsc::channel();
    let screen = DesktopScreen { what, fps };
    let (log, stop) = (measured.clone(), stopped.clone());
    let begin = Instant::now();
    let worker = std::thread::spawn(move || {
        let mut first = None;
        let on_frame = move |frame: &DesktopFrame| {
            let mut log = log.lock().unwrap();
            let since = first.get_or_insert_with(Instant::now).elapsed();
            log.fps = log.frames as f64 / since.as_secs_f64().max(1e-3);
            log.frames += 1;
            log.modern = screen::is_modern();
            log.width = frame.width() as u32;
            log.height = frame.height() as u32;
            drop(log);
            look(frame);
        };
        let mut ended = None;
        let on_end = || ended = Some(begin.elapsed());
        let took = run(
            &screen,
            stop,
            started,
            || Wanted::ForViewers,
            on_frame,
            on_end,
        );
        (took, ended)
    });
    result
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| anyhow!("screen capture didn't start"))??;
    while begin.elapsed() < time && !worker.is_finished() {
        std::thread::sleep(Duration::from_millis(10));
    }
    stopped.store(true, Ordering::Relaxed);
    let (took, ended) = worker.join().map_err(|_| anyhow!("capture crashed"))?;
    let measured = *measured.lock().unwrap();
    Ok(Measured {
        took,
        ended,
        ..measured
    })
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
    #[test]
    fn a_closed_window_ends_the_stream_and_a_late_one_doesnt() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let (open, closed) = (|| Some(true), || Some(false));
        // Closed while WebRTC goes on repeating the last picture.
        let mut health = Health::default();
        assert!(!health.has_ended(false, at(0), open));
        assert!(!health.has_ended(false, at(999), closed));
        assert!(health.has_ended(false, at(1_000), closed));
        // Late, comes after all, and is late again.
        let mut health = Health::default();
        for ms in [0, 5_000, 9_999] {
            assert!(!health.has_ended(true, at(ms), open), "at {ms}");
        }
        assert!(!health.has_ended(false, at(11_000), open));
        assert!(!health.has_ended(true, at(12_000), open));
        assert!(!health.has_ended(true, at(21_000), open));
        assert!(health.has_ended(true, at(22_001), open));
        // Failing and closed, or a system that can't tell.
        assert!(Health::default().has_ended(true, at(0), closed));
        assert!(Health::default().has_ended(true, at(0), || None));
        assert!(!Health::default().has_ended(false, at(0), || None));
    }

    #[test]
    fn only_slow_capture_is_complained_about() {
        let start = Instant::now();
        let complaints = |every: u64, took: u64| -> Vec<String> {
            let mut pace = Pace::new(60);
            let pictures = (0..5_000 / every).map(|n| start + Duration::from_millis(n * every));
            pictures
                .filter_map(|at| pace.took(at, Duration::from_millis(took)))
                .collect()
        };
        assert_eq!(complaints(16, 4), Vec::<String>::new());
        // Somebody looks in only now and then.
        assert_eq!(complaints(5_000, 4), Vec::<String>::new());
        let slow = complaints(40, 38);
        assert_eq!(slow.len(), 2, "{slow:?}");
        assert!(slow[0].contains("25 of 60 pictures"), "{slow:?}");
        assert!(slow[0].contains("one takes 38 ms"), "{slow:?}");
    }
}
