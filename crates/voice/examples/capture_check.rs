//! Checks screen capture on this computer: lists what can be shared, then
//! captures the first screen for a few seconds and prints the result. With a
//! window's title: captures that window until it's closed, for so many seconds
//! at most, and says when it noticed. With a place in the picture as well:
//! says how much stands out around it, as the mouse pointer does on a plain
//! window. CI runs all three.
//!
//! ```sh
//! cargo run --release -p nerve-voice --example capture_check
//! cargo run --release -p nerve-voice --example capture_check TITLE SECONDS
//! cargo run --release -p nerve-voice --example capture_check TITLE SECONDS X Y
//! ```

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use libwebrtc::desktop_capturer::DesktopFrame;

use nerve_voice::desktop::{self, Capturable, Kind};

fn main() -> anyhow::Result<()> {
    if desktop::SYSTEM_PICKER {
        println!("this system shows its own picker; nothing to list");
        return Ok(());
    }
    let all = desktop::list();
    let mut args = std::env::args().skip(1);
    if let Some(title) = args.next() {
        let seconds = args.next().map_or(Ok(3), |s| s.parse())?;
        // Windows takes a moment to list one that has only just opened.
        let start = Instant::now();
        let mut found = all.into_iter().find(|c| c.title == title);
        while found.is_none() && start.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(100));
            found = desktop::list().into_iter().find(|c| c.title == title);
        }
        let what = found.ok_or_else(|| anyhow::anyhow!("no window “{title}”"))?;
        let place = match (args.next(), args.next()) {
            (Some(x), Some(y)) => Some((x.parse()?, y.parse()?)),
            _ => None,
        };
        return check(what, 60, seconds, place);
    }
    for c in &all {
        println!("{:?}: {}", c.kind, c.title);
    }
    let screen = all
        .into_iter()
        .find(|c| c.kind == Kind::Screen)
        .ok_or_else(|| anyhow::anyhow!("no screen to capture"))?;
    check(screen, 30, 3, None)
}

/// How many pixels within 40 of `(x, y)` haven't the colour most of them have.
fn standing_out(frame: &DesktopFrame, (x, y): (usize, usize)) -> usize {
    let mut colors = HashMap::<&[u8], usize>::new();
    let rows = frame.data().chunks(frame.stride() as usize);
    for row in rows.take(y + 40).skip(y.saturating_sub(40)) {
        let row = &row[..frame.width() as usize * 4];
        for pixel in row.chunks(4).take(x + 40).skip(x.saturating_sub(40)) {
            *colors.entry(&pixel[..3]).or_default() += 1;
        }
    }
    colors.values().sum::<usize>() - colors.values().max().unwrap_or(&0)
}

fn check(
    what: Capturable,
    fps: u32,
    seconds: u64,
    place: Option<(usize, usize)>,
) -> anyhow::Result<()> {
    let stand_out = Arc::new(Mutex::new(None));
    let last = stand_out.clone();
    let look = move |frame: &DesktopFrame| {
        *last.lock().unwrap() = place.map(|place| standing_out(frame, place));
    };
    let m = desktop::measure(what, fps, Duration::from_secs(seconds), look)?;
    println!(
        "captured {}x{} at {:.1} fps (asked for {fps}), one takes {:.1} ms{}",
        m.width,
        m.height,
        m.fps,
        m.took.as_secs_f64() * 1e3,
        match m.modern {
            Some(true) => ", the modern way",
            Some(false) => ", the old way",
            None => "",
        },
    );
    if let Some(ended) = m.ended {
        println!("it was gone after {:.1} s", ended.as_secs_f64());
    }
    if let Some(pixels) = *stand_out.lock().unwrap() {
        println!("{pixels} pixels stand out");
    }
    anyhow::ensure!(m.frames > 0, "no picture captured");
    Ok(())
}
