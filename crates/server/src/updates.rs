//! Hands out new versions of the app, so that apps only ever talk to their
//! own server, and never get one that doesn't fit it.
//!
//! What to hand out lies in the folder `updates` of the data directory:
//! `update.json` and the files it names. The server fetches the latest
//! release from GitHub by itself; where it can't, the owner can copy the
//! files of a release there.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path as FilePath, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use nerve_proto::{PROTOCOL_VERSION, ServerEvent, SignedRelease};
use nerve_update::{PublicKey, Release, UPDATE_FILE, Version};
use serde::Deserialize;

use crate::AppState;
use crate::api::Error;
use crate::auth::CurrentUser;
use crate::hub::Audience;
use crate::pace::{Pace, paced};

/// How often to look into the folder, and how often on GitHub.
const LOOK_EVERY: Duration = Duration::from_secs(60);
const LOOKS_PER_FETCH: u32 = 10;
/// More than any file of a release.
const LARGEST: u64 = 500_000_000;

/// For everyone together, because it goes out through a home connection that
/// calls and streams need more. There's another reason not to be quicker: 20 s
/// after their start, apps up to 0.2.7 take away what they are installing. The
/// download (33 MB) must not be done by then.
pub const DEFAULT_MBIT: u32 = 8;

struct Current {
    signed: SignedRelease,
    release: Release,
}

pub struct Updates {
    folder: Option<PathBuf>,
    key: PublicKey,
    current: Mutex<Option<Arc<Current>>>,
    pace: Arc<Pace>,
}

impl Updates {
    /// Hand out nothing.
    pub fn none() -> Self {
        Self {
            folder: None,
            key: PublicKey::of_releases(),
            current: Mutex::default(),
            pace: Arc::new(Pace::new(DEFAULT_MBIT)),
        }
    }

    /// Hand out what's in `folder` if it's signed with `key`, at no more than
    /// `mbit` Mbit/s altogether.
    pub fn of(folder: PathBuf, key: PublicKey, mbit: u32) -> Self {
        Self {
            folder: Some(folder),
            key,
            pace: Arc::new(Pace::new(mbit)),
            ..Self::none()
        }
    }

    fn current(&self) -> Option<Arc<Current>> {
        let current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        current.clone()
    }

    fn open(&self, signed: &SignedRelease) -> anyhow::Result<Release> {
        let release = self.key.open(signed)?;
        ensure!(
            release.protocol == PROTOCOL_VERSION,
            "Nerve {} doesn't fit this server: install its nerve-server first",
            release.version
        );
        Ok(release)
    }

    /// Take up what's in the folder. Its version, if that is news.
    fn look(&self) -> anyhow::Result<Option<Version>> {
        let Some(folder) = &self.folder else {
            return Ok(None);
        };
        let update = match std::fs::read(folder.join(UPDATE_FILE)) {
            Ok(update) => update,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err).context("reading update.json"),
        };
        let signed: SignedRelease =
            serde_json::from_slice(&update).context("reading update.json")?;
        if self.current().is_some_and(|c| c.signed == signed) {
            return Ok(None);
        }
        let release = self.open(&signed)?;
        // Someone may be copying them right now; the next look will tell.
        for file in release.files.values() {
            let packed = std::fs::read(folder.join(&file.name))
                .with_context(|| format!("reading {}", file.name))?;
            file.check(&packed)?;
        }
        let version = release.version.clone();
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        *current = Some(Arc::new(Current { signed, release }));
        Ok(Some(version))
    }

    /// Bring the latest release from GitHub into the folder.
    fn fetch(&self, github: &GitHub) -> anyhow::Result<()> {
        let Some(folder) = &self.folder else {
            return Ok(());
        };
        let files = github.latest_release()?;
        let Some(update) = files.get(UPDATE_FILE) else {
            return Ok(());
        };
        let update = github.file(update)?;
        let signed: SignedRelease =
            serde_json::from_slice(&update).context("reading update.json")?;
        let current = self.current();
        if current.as_ref().is_some_and(|c| c.signed == signed) {
            return Ok(());
        }
        let release = self.open(&signed)?;
        if current.is_some_and(|c| c.release.version >= release.version) {
            return Ok(());
        }
        tracing::info!("fetching Nerve {} from GitHub", release.version);
        std::fs::create_dir_all(folder)?;
        for file in release.files.values() {
            let there = std::fs::read(folder.join(&file.name));
            if there.is_ok_and(|packed| file.check(&packed).is_ok()) {
                continue;
            }
            let from = files
                .get(&file.name)
                .with_context(|| format!("the release lacks {}", file.name))?;
            let packed = github.file(from)?;
            file.check(&packed)?;
            write(&folder.join(&file.name), &packed)?;
        }
        // Last: from now on the new files are handed out.
        write(&folder.join(UPDATE_FILE), &update)?;
        for entry in std::fs::read_dir(folder)?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let ours = name.starts_with("nerve-") && name.ends_with(".gz");
            if ours && !release.files.values().any(|f| f.name == name) {
                // Someone may still be downloading it; then the next time.
                let _ = std::fs::remove_file(entry.path());
            }
        }
        Ok(())
    }
}

/// Never leaves half a file under this name.
fn write(path: &FilePath, content: &[u8]) -> anyhow::Result<()> {
    let part = path.with_extension("part");
    let mut file = std::fs::File::create(&part)?;
    file.write_all(content)?;
    file.sync_all()?;
    std::fs::rename(&part, path).with_context(|| format!("writing {}", path.display()))
}

/// Where releases come from.
#[derive(Clone)]
pub struct GitHub {
    http: ureq::Agent,
    api: String,
    repository: String,
    token: Option<String>,
}

impl GitHub {
    /// `repository` as "owner/name". Only a private one needs a token, which
    /// must be allowed to read its contents.
    pub fn new(repository: &str, token: Option<&str>) -> Self {
        Self::at("https://api.github.com", repository, token)
    }

    pub fn at(api: &str, repository: &str, token: Option<&str>) -> Self {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let tls = ureq::tls::TlsConfig::builder()
            .unversioned_rustls_crypto_provider(provider)
            .build();
        // On to another host, which is where GitHub keeps the files, it goes
        // without the token.
        let http = ureq::Agent::config_builder()
            .tls_config(tls)
            .user_agent("nerve-server")
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_global(Some(Duration::from_secs(900)))
            .http_status_as_error(false)
            .build()
            .into();
        Self {
            http,
            api: api.into(),
            repository: repository.trim().into(),
            token: token
                .map(|token| token.trim().to_owned())
                .filter(|token| !token.is_empty()),
        }
    }

    fn get(&self, url: &str, accept: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let mut request = self.http.get(url).header("Accept", accept);
        if let Some(token) = &self.token {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        let mut reply = request.call().context("asking GitHub")?;
        match reply.status().as_u16() {
            200 => {
                let body = reply.body_mut().with_config().limit(LARGEST);
                Ok(Some(body.read_to_vec().context("reading from GitHub")?))
            }
            404 => Ok(None),
            401 | 403 if self.token.is_some() => {
                bail!("GitHub doesn't accept the token (it may have expired)")
            }
            // Without a token, it answers 60 questions an hour per address.
            403 | 429 => bail!("GitHub wants to be asked less often"),
            status => bail!("GitHub answered with {status}"),
        }
    }

    /// Its files and where they are. Drafts and test versions don't count.
    fn latest_release(&self) -> anyhow::Result<HashMap<String, String>> {
        #[derive(Deserialize)]
        struct Latest {
            assets: Vec<Asset>,
        }
        #[derive(Deserialize)]
        struct Asset {
            name: String,
            url: String,
        }
        let url = format!("{}/repos/{}/releases/latest", self.api, self.repository);
        let Some(latest) = self.get(&url, "application/vnd.github+json")? else {
            // Also what one gets who may not see the repository.
            tracing::debug!("no release of {} on GitHub", self.repository);
            return Ok(HashMap::new());
        };
        let latest: Latest = serde_json::from_slice(&latest).context("reading the release")?;
        Ok(latest.assets.into_iter().map(|a| (a.name, a.url)).collect())
    }

    fn file(&self, url: &str) -> anyhow::Result<Vec<u8>> {
        self.get(url, "application/octet-stream")?
            .context("GitHub no longer has the file")
    }
}

/// Look for a new version, first on GitHub if given, and tell everyone who
/// is connected.
pub async fn check(state: &AppState, github: Option<&GitHub>) -> anyhow::Result<()> {
    let (updates, github) = (state.updates.clone(), github.cloned());
    let (fetched, found) = tokio::task::spawn_blocking(move || {
        let fetched = github.map_or(Ok(()), |github| updates.fetch(&github));
        (fetched, updates.look())
    })
    .await?;
    if let Some(version) = found? {
        tracing::info!("handing out Nerve {version}");
        let version = version.to_string();
        let event = ServerEvent::AppReleased { version };
        state.hub.publish(&event, Audience::All);
    }
    fetched
}

/// Check again and again, for as long as the server runs.
pub async fn keep_checking(state: AppState, github: Option<GitHub>) {
    let mut every = tokio::time::interval(LOOK_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut said = String::new();
    for n in (0..LOOKS_PER_FETCH).cycle() {
        every.tick().await;
        let fetches = n == 0;
        let github = github.as_ref().filter(|_| fetches);
        // The same trouble needs to be told only once.
        match check(&state, github).await {
            Ok(()) if fetches => said.clear(),
            Ok(()) => {}
            Err(err) => {
                let err = format!("{err:#}");
                if err != said {
                    tracing::warn!("updates of the app: {err}");
                    said = err;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// API

fn no_update() -> Error {
    Error::not_found("no such version of the app here")
}

pub async fn latest(
    State(state): State<AppState>,
    _: CurrentUser,
) -> Result<Json<SignedRelease>, Error> {
    let current = state.updates.current().ok_or_else(no_update)?;
    Ok(Json(current.signed.clone()))
}

pub async fn file(
    State(state): State<AppState>,
    _: CurrentUser,
    Path((version, platform)): Path<(String, String)>,
) -> Result<Response, Error> {
    let updates = state.updates;
    let current = updates.current().ok_or_else(no_update)?;
    let file = current.release.files.get(&platform);
    let file = file.filter(|_| current.release.version.to_string() == version);
    let (Some(file), Some(folder)) = (file, &updates.folder) else {
        return Err(no_update());
    };
    let open = tokio::fs::File::open(folder.join(&file.name))
        .await
        .context("opening an update")?;
    let headers = [
        (CONTENT_TYPE, "application/gzip".to_owned()),
        (CONTENT_LENGTH, file.size.to_string()),
    ];
    Ok((headers, paced(open, updates.pace.clone(), || true)).into_response())
}
