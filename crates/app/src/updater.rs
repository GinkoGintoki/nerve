//! Keeps the app up to date: fetches new versions from the Nerve server and
//! puts them in this program's place. The next start runs the new one.

use std::sync::Arc;
use std::time::Duration;

use nerve_update::{PLATFORM, Program, PublicKey, RELEASE, Release, Version};
use tokio::sync::Mutex;

use crate::client::Api;

/// How a look for a new version ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Update {
    /// It's installed and runs from the next start on.
    Installed(Version),
    /// There is one, but it can't be installed here.
    Refused { version: Version, why: String },
}

/// Cheap to clone; all clones install the same version only once.
#[derive(Clone)]
pub struct Updater {
    program: Program,
    platform: &'static str,
    key: PublicKey,
    /// Installed: this program's version, until there was an update.
    version: Arc<Mutex<Version>>,
    running: Version,
}

impl Updater {
    /// Only releases update themselves, see [`RELEASE`].
    pub fn of_this_app() -> Option<Self> {
        let running = Version::parse(RELEASE?).ok()?;
        let program = Program::running().ok()?;
        Some(Self::new(
            program,
            PLATFORM?,
            PublicKey::of_releases(),
            running,
        ))
    }

    pub fn new(program: Program, platform: &'static str, key: PublicKey, running: Version) -> Self {
        Self {
            program,
            platform,
            key,
            version: Arc::new(Mutex::new(running.clone())),
            running,
        }
    }

    pub fn program(&self) -> &Program {
        &self.program
    }

    /// Remove the version before this one, once this one has shown that it
    /// works.
    pub async fn tidy_later(self) {
        tokio::time::sleep(Duration::from_secs(20)).await;
        self.tidy().await;
    }

    pub async fn tidy(&self) {
        // Not while the next version is being put in place.
        let _installed = self.version.lock().await;
        self.program.tidy();
    }

    /// Install what the server hands out, if it's newer. An error means that
    /// it's worth trying again later.
    pub async fn check(&self, api: &Api) -> anyhow::Result<Option<Update>> {
        // Whoever comes second waits, and then finds it installed.
        let mut installed = self.version.lock().await;
        let news = |installed: &Version| {
            (*installed > self.running).then(|| Update::Installed(installed.clone()))
        };
        let Some(signed) = api.latest_release().await? else {
            return Ok(news(&installed));
        };
        let Release { version, files, .. } = self.key.open(&signed)?;
        let Some(file) = files.get(self.platform).cloned() else {
            return Ok(news(&installed));
        };
        if version <= *installed {
            return Ok(news(&installed));
        }
        log::info!("fetching Nerve {version}");
        let packed = api
            .release_file(&version.to_string(), self.platform, file.size)
            .await?;
        let (program, new) = (self.program.clone(), version.clone());
        let replaced =
            tokio::task::spawn_blocking(move || program.replace(&packed, &file, &new)).await?;
        if let Err(err) = replaced {
            let why = format!("{err:#}");
            log::warn!("Nerve {version} can't be installed: {why}");
            return Ok(Some(Update::Refused { version, why }));
        }
        log::info!("Nerve {version} is installed");
        *installed = version;
        Ok(news(&installed))
    }
}
