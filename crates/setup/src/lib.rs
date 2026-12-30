//! Nerve as an installed program, on Windows: a folder of its own, shortcuts,
//! and an entry in Windows' list of apps. All of it is for one user, so nobody
//! has to be an administrator.
//!
//! There is no installer to download: `nerve.exe` asks at its first start, and
//! then puts a copy of itself there. From then on it updates itself in that
//! place, like anywhere else (`nerve-update`).

#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(not(windows), path = "elsewhere.rs")]
mod system;

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, ensure};
use nerve_update::{Program, Version};

/// What Windows calls it, everywhere.
const NAME: &str = "Nerve";
const FILE: &str = "nerve.exe";
/// How Windows starts it when it is to go.
pub const REMOVE: &str = "--uninstall";
/// Without asking, for programs that remove programs.
pub const QUIET: &str = "--quiet";

/// How long an open Nerve may take to close.
const CLOSES_WITHIN: Duration = Duration::from_secs(8);

/// Where an installed Nerve is, and what leads to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Home {
    /// Nothing else is in there.
    folder: PathBuf,
    shortcuts: Vec<PathBuf>,
    /// For the list of apps, in the registry below HKEY_CURRENT_USER.
    entry: String,
}

/// What an app that was just started does.
#[derive(Debug, PartialEq, Eq)]
pub enum Start {
    Open,
    /// Ask whether to install it, in place of a version that is older.
    Offer {
        instead_of: Option<Version>,
    },
    /// This is some download from before. The installed one is as new, or newer.
    OpenInstalled,
}

impl Home {
    /// None where Nerve can't be installed: only Windows has it.
    pub fn of_this_user() -> Option<Self> {
        let places = system::places()?;
        Some(Self {
            folder: places.programs.join(NAME),
            shortcuts: [places.start_menu, places.desktop]
                .into_iter()
                .flatten()
                .map(|folder| folder.join(format!("{NAME}.lnk")))
                .collect(),
            entry: format!(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{NAME}"),
        })
    }

    /// Somewhere else, for tests.
    pub fn at(folder: PathBuf, shortcuts: Vec<PathBuf>, entry: String) -> Self {
        Self {
            folder,
            shortcuts,
            entry,
        }
    }

    pub fn program(&self) -> Program {
        Program::at(self.folder.join(FILE))
    }

    /// What `running` does now that it was started. `declined`: it was asked
    /// before whether to install itself, and the answer was no.
    pub fn start(&self, running: &Program, version: &Version, declined: bool) -> Start {
        if self.program().is(running) {
            return Start::Open;
        }
        decide(version, self.program().version(), declined)
    }

    /// Put `from` there, so that it can be started like any other program.
    pub fn install(&self, from: &Program, version: &Version) -> anyhow::Result<()> {
        let program = self.program();
        let is_new = !program.path().exists();
        ensure!(
            system::close_others(&self.folder, CLOSES_WITHIN),
            "Nerve is still open. Close it and try again"
        );
        program.copy_from(from, version)?;
        program.tidy();
        // From here on it works; the rest is comfort.
        self.enter(version)
            .unwrap_or_else(|err| log::warn!("not in the list of apps: {err:#}"));
        // Whoever deleted a shortcut doesn't want it back with a new version.
        for at in self.shortcuts.iter().filter(|_| is_new) {
            system::make_shortcut(at, program.path())
                .unwrap_or_else(|err| log::warn!("no shortcut {}: {err:#}", at.display()));
        }
        Ok(())
    }

    fn enter(&self, version: &Version) -> anyhow::Result<()> {
        let program = self.program();
        let bytes = std::fs::metadata(program.path())?.len();
        let program = text(program.path())?;
        let remove = format!("\"{program}\" {REMOVE}");
        system::write_entry(
            &self.entry,
            &[
                ("DisplayName", NAME),
                ("DisplayVersion", &version.to_string()),
                ("DisplayIcon", program),
                ("Publisher", NAME),
                ("InstallLocation", text(&self.folder)?),
                ("UninstallString", &remove),
                ("QuietUninstallString", &format!("{remove} {QUIET}")),
            ],
            &[
                // In kB.
                ("EstimatedSize", (bytes / 1024).try_into()?),
                ("NoModify", 1),
                ("NoRepair", 1),
            ],
        )
    }

    /// After an update, the list of apps still has the version from before.
    pub fn keep_up(&self, version: &Version) {
        let said = system::entry_version(&self.entry);
        if said.is_some_and(|said| said != version.to_string())
            && let Err(err) = self.enter(version)
        {
            log::warn!("the list of apps has an old version: {err:#}");
        }
    }

    /// Bring the installed Nerve to the front, if it's open already.
    pub fn show_open_one(&self) -> bool {
        system::show_other(&self.folder)
    }

    /// Remove all that [`install`](Self::install) made. The program itself goes
    /// a moment later: it's usually the one that does this.
    pub fn remove(&self) -> anyhow::Result<()> {
        ensure!(
            system::close_others(&self.folder, CLOSES_WITHIN),
            "Nerve is still open. Close it and try again"
        );
        for shortcut in &self.shortcuts {
            match std::fs::remove_file(shortcut) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                    log::warn!("{} stays: {err}", shortcut.display());
                }
                _ => {}
            }
        }
        // The program first: without the entry, nobody could try again.
        system::delete_soon(&self.folder, FILE).context("removing the program")?;
        system::remove_entry(&self.entry).context("the list of apps")
    }
}

/// `installed`: the version of the one in its place, if there is one.
fn decide(running: &Version, installed: Option<Version>, declined: bool) -> Start {
    match installed {
        // Somebody tries out a version that isn't for everyone.
        _ if !running.pre.is_empty() => Start::Open,
        Some(installed) if installed >= *running => Start::OpenInstalled,
        _ if declined => Start::Open,
        instead_of => Start::Offer { instead_of },
    }
}

fn text(path: &Path) -> anyhow::Result<&str> {
    path.to_str()
        .with_context(|| format!("{} can't be written down", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(text: &str) -> Version {
        text.parse().unwrap()
    }

    #[test]
    fn the_first_start_asks_and_later_ones_lead_to_the_installed_one() {
        let start = |running, installed: Option<&str>, declined| {
            decide(&version(running), installed.map(version), declined)
        };
        let offer = |instead_of: Option<&str>| Start::Offer {
            instead_of: instead_of.map(version),
        };
        assert_eq!(start("0.2.7", None, false), offer(None));
        assert_eq!(start("0.2.7", None, true), Start::Open, "asked before");

        // The file in "Downloads" is started once more.
        assert_eq!(start("0.2.7", Some("0.2.7"), false), Start::OpenInstalled);
        assert_eq!(start("0.2.7", Some("0.3.0"), false), Start::OpenInstalled);
        assert_eq!(start("0.2.7", Some("0.3.0"), true), Start::OpenInstalled);
        // Never back to an older one.
        assert_eq!(start("0.3.0", Some("0.2.7"), false), offer(Some("0.2.7")));

        for installed in [None, Some("0.2.7"), Some("0.3.0")] {
            assert_eq!(start("0.3.0-test.1", installed, false), Start::Open);
        }
    }
}
