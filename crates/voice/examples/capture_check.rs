//! Checks screen capture on this computer: lists what can be shared, then
//! captures the first screen for a few seconds and prints the result.
//! CI runs it on Windows and Linux.
//!
//! ```sh
//! cargo run --release -p nerve-voice --example capture_check
//! ```

use std::time::Duration;

use nerve_voice::desktop::{self, Kind};

const FPS: u32 = 30;
const SECONDS: u64 = 3;

fn main() -> anyhow::Result<()> {
    if desktop::SYSTEM_PICKER {
        println!("this system shows its own picker; nothing to list");
        return Ok(());
    }
    let all = desktop::list();
    for c in &all {
        println!("{:?}: {}", c.kind, c.title);
    }
    let screen = all
        .into_iter()
        .find(|c| c.kind == Kind::Screen)
        .ok_or_else(|| anyhow::anyhow!("no screen to capture"))?;
    let m = desktop::measure(screen, FPS, Duration::from_secs(SECONDS))?;
    let fps = m.frames as f64 / SECONDS as f64;
    println!(
        "captured {}x{} at {fps:.1} fps (asked for {FPS})",
        m.width, m.height
    );
    anyhow::ensure!(m.frames > 0, "no picture captured");
    Ok(())
}
