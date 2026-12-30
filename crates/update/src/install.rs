//! Putting a new version in the place of the running program.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use flate2::read::GzDecoder;
use semver::Version;

use crate::ReleaseFile;

/// Far more than Nerve will ever need; just so that a mistake can't fill the
/// disk.
const LARGEST: u64 = 1 << 30;
/// Virus scanners look at a new program before it may start.
const FIRST_START: Duration = Duration::from_secs(60);
/// Set for a program that was started by the one it replaces.
const AFTER: &str = "NERVE_AFTER_UPDATE";

/// The file of a program that can be replaced while it runs.
#[derive(Debug, Clone)]
pub struct Program(PathBuf);

impl Program {
    /// Call it early: some systems follow the file once it's renamed.
    pub fn running() -> io::Result<Self> {
        std::env::current_exe().map(Self)
    }

    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// A file beside this one, of this process alone.
    fn beside(&self, what: &str) -> PathBuf {
        let name = self.0.file_name().unwrap_or_default().to_string_lossy();
        // Windows starts only what ends like this.
        let end = std::env::consts::EXE_SUFFIX;
        let id = std::process::id();
        self.0.with_file_name(format!("{name}.{what}-{id}{end}"))
    }

    /// Put `packed` in this program's place, if it is what `file` says and
    /// starts here. The running one goes on; its file is only renamed.
    pub fn replace(
        &self,
        packed: &[u8],
        file: &ReleaseFile,
        version: &Version,
    ) -> anyhow::Result<()> {
        file.check(packed)?;
        let new = Temporary(self.beside("new"));
        write(GzDecoder::new(packed), &new.0, &self.0)
            .with_context(|| format!("writing to {}", new.0.display()))?;
        self.put_in_place(new, version)
    }

    /// Put a copy of `from` here, where there may be another version already
    /// or nothing at all. That one may be running.
    pub fn copy_from(&self, from: &Self, version: &Version) -> anyhow::Result<()> {
        if let Some(folder) = self.0.parent() {
            fs::create_dir_all(folder).with_context(|| format!("making {}", folder.display()))?;
        }
        let new = Temporary(self.beside("new"));
        // Only what's in it: on Windows, a copied file would go on counting as
        // a download that has to be asked about.
        File::open(&from.0)
            .and_then(|content| write(content, &new.0, &from.0))
            .with_context(|| format!("writing to {}", new.0.display()))?;
        self.put_in_place(new, version)
    }

    fn put_in_place(&self, new: Temporary, version: &Version) -> anyhow::Result<()> {
        let says = first_words(&new.0).context("trying out the new version")?;
        ensure!(
            says.split_whitespace().last() == Some(&version.to_string()),
            "the new version says it is {says:?} instead of {version}"
        );
        let old = self.beside("old");
        let replaces = self.0.exists();
        if replaces {
            patiently(|| fs::rename(&self.0, &old)).context("moving the old version away")?;
        }
        if let Err(err) = patiently(|| fs::rename(&new.0, &self.0)) {
            if replaces {
                fs::rename(&old, &self.0).context("putting the old version back")?;
            }
            return Err(err).context("moving the new version into place");
        }
        Ok(())
    }

    /// Which version it is, if it's there and starts.
    pub fn version(&self) -> Option<Version> {
        if !self.0.is_file() {
            return None;
        }
        let says = first_words(&self.0).ok()?;
        says.split_whitespace().last()?.parse().ok()
    }

    /// Whether both are one and the same file.
    pub fn is(&self, other: &Self) -> bool {
        let real = |program: &Self| fs::canonicalize(&program.0).ok();
        real(self).is_some_and(|file| real(other) == Some(file))
    }

    /// Remove what earlier updates left behind. Files still in use stay.
    pub fn tidy(&self) {
        let (Some(dir), Some(name)) = (self.0.parent(), self.0.file_name()) else {
            return;
        };
        let name = name.to_string_lossy();
        let left = [format!("{name}.old-"), format!("{name}.new-")];
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let found = entry.file_name();
            if left.iter().any(|l| found.to_string_lossy().starts_with(l)) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

/// Gone when dropped, unless it was moved away.
struct Temporary(PathBuf);

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn write(content: impl Read, to: &Path, like: &Path) -> io::Result<()> {
    let mut out = File::create(to)?;
    let written = io::copy(&mut content.take(LARGEST), &mut out)?;
    if written == LARGEST {
        return Err(io::Error::other("too large"));
    }
    out.flush()?;
    out.sync_all()?;
    // Above all: that it may be started. Windows only knows "read-only", which
    // would be in the way of the next version.
    if cfg!(unix) {
        fs::set_permissions(to, fs::metadata(like)?.permissions())?;
    }
    Ok(())
}

/// What a program answers to `--version`. It doesn't get that far if this
/// computer lacks something it needs.
fn first_words(program: &Path) -> anyhow::Result<String> {
    let mut started = patiently(|| {
        Command::new(program)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
    })?;
    let since = Instant::now();
    let status = loop {
        if let Some(status) = started.try_wait()? {
            break status;
        }
        if since.elapsed() > FIRST_START {
            let _ = started.kill();
            let _ = started.wait();
            bail!("it doesn't answer");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    ensure!(status.success(), "it ended with {status}");
    let mut words = String::new();
    if let Some(out) = started.stdout.take() {
        out.take(1000).read_to_string(&mut words)?;
    }
    Ok(words.trim().to_owned())
}

/// Virus scanners hold on to new files for a moment.
fn patiently<T>(mut attempt: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for _ in 0..10 {
        match attempt() {
            Err(err) if in_use(&err) => std::thread::sleep(Duration::from_millis(200)),
            done => return done,
        }
    }
    attempt()
}

fn in_use(err: &io::Error) -> bool {
    // Windows: "access denied", "used by another process". Linux: "text file
    // busy", while another thread happens to start a program.
    match err.raw_os_error() {
        Some(5 | 32) => cfg!(windows),
        Some(26) => cfg!(unix),
        _ => false,
    }
}

/// Start `program`, which then waits until this process has ended (see
/// [`wait_for_previous`]). End soon.
pub fn start_again(program: &Program) -> io::Result<()> {
    let mut command = Command::new(&program.0);
    command.args(std::env::args_os().skip(1));
    command.env(AFTER, "1").stdin(Stdio::piped());
    #[cfg(unix)]
    {
        // Not ended along with what started this one, such as a terminal.
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
    }
    let mut started = command.spawn()?;
    // The system closes it when this process ends, however that happens.
    std::mem::forget(started.stdin.take());
    Ok(())
}

/// If this program was started to replace a running one, wait for that one to
/// end: both would write the same log and settings.
pub fn wait_for_previous() {
    if std::env::var_os(AFTER).is_none() {
        return;
    }
    let (ended, wait) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = io::copy(&mut io::stdin(), &mut io::sink());
        let _ = ended.send(());
    });
    let _ = wait.recv_timeout(Duration::from_secs(10));
}
