//! Stands in for the app in this crate's tests.

use std::fs::OpenOptions;
use std::io::Write;
use std::time::Duration;

use nerve_update::{Program, VERSION, start_again, wait_for_previous};

fn main() -> anyhow::Result<()> {
    // Before anything else, also before it waits: that's what a new version
    // is asked while the old one runs.
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("nerve {VERSION}");
        return Ok(());
    }
    let started_again = std::env::var_os("NERVE_AFTER_UPDATE").is_some();
    wait_for_previous();
    let notes = std::env::args().nth(1).expect("a file for notes");
    let note = |text: &str| {
        let mut file = OpenOptions::new().append(true).create(true).open(&notes)?;
        writeln!(file, "{text}")
    };
    if started_again {
        note("second started")?;
    } else {
        start_again(&Program::running()?)?;
        std::thread::sleep(Duration::from_millis(500));
        note("first ends")?;
    }
    Ok(())
}
