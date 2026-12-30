//! Notes about what went on, for finding out why something doesn't work on
//! a friend's computer: in `nerve.log` next to the settings (on Windows the
//! app has no terminal), and in the terminal.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;

const FILE: &str = "nerve.log";
/// From when the app ran the time before.
const PREVIOUS: &str = "nerve-previous.log";
pub(crate) const FILES: [&str; 2] = [FILE, PREVIOUS];
/// Our own notes, but only trouble from everyone else. `RUST_LOG` changes it.
const DEFAULT: &str = "warn,nerve_app=info,nerve_voice=info,nerve_capture=info,nerve_setup=info";

fn logger() -> env_logger::Builder {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(DEFAULT))
}

/// Notes that nobody keeps.
pub fn to_terminal() {
    logger().init();
}

/// Start taking notes. Without a file if that can't be written.
pub fn start(dir: &Path) {
    let mut logger = logger();
    match open(dir) {
        Ok(file) => {
            logger.target(env_logger::Target::Pipe(Box::new(Both(file))));
        }
        Err(err) => eprintln!("no log file in {}: {err}", dir.display()),
    }
    logger.init();
    let (version, os, arch) = (
        nerve_update::VERSION,
        std::env::consts::OS,
        std::env::consts::ARCH,
    );
    log::info!("Nerve {version} on {os} {arch}");
    let usual = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        log::error!("{panic}");
        usual(panic);
    }));
}

fn open(dir: &Path) -> io::Result<File> {
    fs::create_dir_all(dir)?;
    let file = dir.join(FILE);
    if file.exists() {
        fs::rename(&file, dir.join(PREVIOUS))?;
    }
    File::create(file)
}

struct Both(File);

impl Write for Both {
    fn write(&mut self, text: &[u8]) -> io::Result<usize> {
        // Windows apps have no terminal to write to.
        let _ = io::stderr().write_all(text);
        self.0.write_all(text)?;
        Ok(text.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_notes_of_the_last_two_runs_are_kept() {
        let dir = std::env::temp_dir().join(format!("nerve-log-{}", std::process::id()));
        for run in ["first", "second", "third"] {
            Both(open(&dir).unwrap()).write_all(run.as_bytes()).unwrap();
        }
        assert_eq!(fs::read_to_string(dir.join(FILE)).unwrap(), "third");
        assert_eq!(fs::read_to_string(dir.join(PREVIOUS)).unwrap(), "second");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_dir_all(dir).unwrap();
    }
}
