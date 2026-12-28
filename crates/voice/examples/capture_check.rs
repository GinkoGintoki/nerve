//! Checks screen capture on this computer: lists what can be shared, then
//! captures the first screen for a few seconds and prints the result. With a
//! window's title: captures that window until it's closed, for so many seconds
//! at most, and says when it noticed. CI runs both.
//!
//! ```sh
//! cargo run --release -p nerve-voice --example capture_check
//! cargo run --release -p nerve-voice --example capture_check TITLE SECONDS
//! ```

use std::time::Duration;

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
        let window = all
            .into_iter()
            .find(|c| c.kind == Kind::Window && c.title == title)
            .ok_or_else(|| anyhow::anyhow!("no window “{title}”"))?;
        return check(window, 60, seconds);
    }
    for c in &all {
        println!("{:?}: {}", c.kind, c.title);
    }
    let screen = all
        .into_iter()
        .find(|c| c.kind == Kind::Screen)
        .ok_or_else(|| anyhow::anyhow!("no screen to capture"))?;
    check(screen, 30, 3)
}

fn check(what: Capturable, fps: u32, seconds: u64) -> anyhow::Result<()> {
    let m = desktop::measure(what, fps, Duration::from_secs(seconds))?;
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
    anyhow::ensure!(m.frames > 0, "no picture captured");
    Ok(())
}
