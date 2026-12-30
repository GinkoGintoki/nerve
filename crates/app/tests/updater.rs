//! The app updates itself from a real Nerve server running in this process.

use std::path::{Path, PathBuf};

use nerve_app::client::Api;
use nerve_app::updater::{Update, Updater};
use nerve_proto::PROTOCOL_VERSION;
use nerve_server::updates::{Updates, check};
use nerve_server::{AppState, db::Db};
use nerve_update::{Program, SecretKey, VERSION, Version, pack};

const NEW: &str = env!("CARGO_BIN_EXE_stand-in-app");

struct Place {
    /// What the server hands out.
    updates: tempfile::TempDir,
    /// Where the app is.
    app: tempfile::TempDir,
    key: SecretKey,
    state: AppState,
    api: Api,
}

impl Place {
    async fn new() -> Self {
        let updates = tempfile::tempdir().unwrap();
        let key = SecretKey::new().unwrap();
        let folder = updates.path().to_owned();
        let db = Db::open_in_memory().unwrap();
        let invite = nerve_server::owner_invite_if_needed(&db).await.unwrap();
        let state = AppState::new(db).with_updates(Updates::of(folder, key.public(), 1000));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = Api::new(&listener.local_addr().unwrap().to_string()).unwrap();
        let forever = std::future::pending();
        tokio::spawn(nerve_server::serve(listener, state.clone(), forever));
        let invite = invite.unwrap();
        let auth = api.register(&invite, "ana", None, "password1").await;
        let token = auth.unwrap().token;
        let place = Self {
            updates,
            app: tempfile::tempdir().unwrap(),
            key,
            state,
            api: api.with_token(token),
        };
        // May be started, as any app: the new one takes that over.
        std::fs::copy(NEW, place.program()).unwrap();
        std::fs::write(place.program(), "the old one").unwrap();
        place
    }

    fn program(&self) -> PathBuf {
        let name = format!("nerve{}", std::env::consts::EXE_SUFFIX);
        self.app.path().join(name)
    }

    fn updater(&self, running: &str) -> Updater {
        let running = Version::parse(running).unwrap();
        let program = Program::at(self.program());
        Updater::new(program, "here", self.key.public(), running)
    }

    /// Release `program` as `version`, signed with `key`.
    async fn release(&self, version: &str, program: &Path, key: &SecretKey) {
        let version = Version::parse(version).unwrap();
        let programs = [("here", program)];
        pack(
            version,
            PROTOCOL_VERSION,
            &programs,
            key,
            self.updates.path(),
        )
        .unwrap();
        check(&self.state, None).await.unwrap();
    }

    fn is_old(&self) -> bool {
        std::fs::read(self.program()).unwrap() == b"the old one"
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_app_updates_itself_once() {
    let place = Place::new().await;
    let updater = place.updater("0.0.1");
    assert_eq!(updater.check(&place.api).await.unwrap(), None);

    place.release(VERSION, Path::new(NEW), &place.key).await;
    let installed = Update::Installed(Version::parse(VERSION).unwrap());
    // Two windows, or a reconnect meanwhile.
    let (one, other) = (updater.clone(), updater.clone());
    let (one, other) = tokio::join!(one.check(&place.api), other.check(&place.api));
    assert_eq!(one.unwrap(), Some(installed.clone()));
    assert_eq!(other.unwrap(), Some(installed.clone()));
    assert_eq!(
        std::fs::read(place.program()).unwrap(),
        std::fs::read(NEW).unwrap()
    );
    let files = std::fs::read_dir(place.app.path()).unwrap().count();
    assert_eq!(files, 2, "the new one and the one before, once");

    // Until it's started again, it goes on saying so; then there's no news.
    assert_eq!(updater.check(&place.api).await.unwrap(), Some(installed));
    let new = place.updater(VERSION);
    assert_eq!(new.check(&place.api).await.unwrap(), None);
}

/// The first look for a new version comes right after the start, and so does
/// tidying up. Up to 0.2.7, that took the new version away.
#[tokio::test(flavor = "multi_thread")]
async fn tidying_up_doesnt_disturb_an_update() {
    let place = Place::new().await;
    let updater = place.updater("0.0.1");
    place.release(VERSION, Path::new(NEW), &place.key).await;
    let mut left = place.program().into_os_string();
    left.push(".old-1");
    let left = PathBuf::from(left);
    std::fs::write(&left, "from an earlier update").unwrap();
    let tidies = updater.clone();
    let tidying = tokio::spawn(async move {
        loop {
            tidies.tidy().await;
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    });
    let found = updater.check(&place.api).await.unwrap();
    tidying.abort();
    assert_eq!(
        found,
        Some(Update::Installed(Version::parse(VERSION).unwrap()))
    );
    assert!(!place.is_old());
    updater.tidy().await;
    assert!(!left.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn what_can_not_run_here_changes_nothing() {
    let place = Place::new().await;
    let updater = place.updater("0.0.1");
    let broken = place.app.path().join("broken");
    std::fs::write(&broken, "not a program").unwrap();
    place.release(VERSION, &broken, &place.key).await;
    let refused = updater.check(&place.api).await.unwrap();
    assert!(
        matches!(refused, Some(Update::Refused { .. })),
        "{refused:?}"
    );
    assert!(place.is_old());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_cant_pass_off_something_else_as_nerve() {
    let place = Place::new().await;
    let mut updater = place.updater("0.0.1");
    place.release(VERSION, Path::new(NEW), &place.key).await;
    // The server is fine with it, but the app knows another key.
    let ours = SecretKey::new().unwrap().public();
    updater = Updater::new(
        updater.program().clone(),
        "here",
        ours,
        Version::new(0, 0, 1),
    );
    let why = updater.check(&place.api).await.unwrap_err();
    assert!(why.to_string().contains("isn't signed by Nerve"), "{why:#}");
    assert!(place.is_old());
}
