//! Handing out new versions of the app, fetched from a pretended GitHub.

mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use nerve_proto::{PROTOCOL_VERSION, ServerEvent, SignedRelease};
use nerve_server::updates::{GitHub, Updates, check};
use nerve_update::{SecretKey, UPDATE_FILE, Version, pack};
use serde_json::json;

/// A folder with a release of these versions of "programs".
fn release(key: &SecretKey, version: &str, protocol: u32) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("program");
    // Noise, which can't be packed, so that it stays large.
    let mut noise = 1u32;
    let next = |_| {
        noise ^= noise << 13;
        noise ^= noise >> 17;
        noise ^= noise << 5;
        noise as u8
    };
    let content: Vec<u8> = (0..300_000).map(next).collect();
    std::fs::write(&program, [version.as_bytes(), &content].concat()).unwrap();
    let programs = [("windows-x64", &*program), ("linux-x64", &*program)];
    let version = Version::parse(version).unwrap();
    pack(version, protocol, &programs, key, dir.path()).unwrap();
    std::fs::remove_file(program).unwrap();
    dir
}

fn names(folder: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(folder).unwrap();
    let mut names: Vec<String> = entries
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[derive(Clone, Default)]
struct Pretended {
    api: String,
    storage: String,
    /// Folder of the latest release.
    latest: Arc<Mutex<Option<std::path::PathBuf>>>,
    /// Files that were downloaded.
    fetched: Arc<Mutex<Vec<String>>>,
    /// Anyone may see it, and nobody shows a token.
    public: bool,
}

impl Pretended {
    fn lets_in(&self, headers: &HeaderMap) -> bool {
        match headers.get("authorization") {
            Some(token) => !self.public && token == "Bearer right",
            None => self.public,
        }
    }
}

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await });
    format!("http://{addr}")
}

/// GitHub's two sides: the API, which wants the token of a private repository,
/// and where it sends you for the files, which must not get it.
async fn pretend(public: bool) -> Pretended {
    async fn latest(State(github): State<Pretended>, headers: HeaderMap) -> Response {
        if !github.lets_in(&headers) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let Some(folder) = github.latest.lock().unwrap().clone() else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let asset =
            |name: &String| json!({ "name": name, "url": format!("{}/file/{name}", github.api) });
        let assets: Vec<_> = names(&folder).iter().map(asset).collect();
        axum::Json(json!({ "tag_name": "v1", "assets": assets })).into_response()
    }
    async fn asset(
        State(github): State<Pretended>,
        UrlPath(name): UrlPath<String>,
        headers: HeaderMap,
    ) -> Response {
        assert!(github.lets_in(&headers));
        assert_eq!(headers.get("accept").unwrap(), "application/octet-stream");
        Redirect::temporary(&format!("{}/{name}", github.storage)).into_response()
    }
    async fn stored(
        State(github): State<Pretended>,
        UrlPath(name): UrlPath<String>,
        headers: HeaderMap,
    ) -> Response {
        if headers.contains_key("authorization") {
            return StatusCode::BAD_REQUEST.into_response();
        }
        let folder = github.latest.lock().unwrap().clone().unwrap();
        let content = std::fs::read(folder.join(&name)).unwrap();
        github.fetched.lock().unwrap().push(name);
        content.into_response()
    }
    let mut github = Pretended {
        public,
        ..Pretended::default()
    };
    let storage = Router::new().route("/{name}", get(stored));
    github.storage = serve(storage.with_state(github.clone())).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    github.api = format!("http://{}", listener.local_addr().unwrap());
    let api = Router::new()
        .route("/repos/me/nerve/releases/latest", get(latest))
        .route("/file/{name}", get(asset))
        .with_state(github.clone());
    tokio::spawn(async move { axum::serve(listener, api).await });
    github
}

#[tokio::test]
async fn a_release_goes_from_github_to_everyone() {
    let key = SecretKey::new().unwrap();
    let data = tempfile::tempdir().unwrap();
    let folder = data.path().join("updates");
    let updates = Updates::of(folder.clone(), key.public(), 1000);
    let s = common::start_with(|state| state.with_updates(updates)).await;
    let owner = s.owner().await;
    let token = Some(owner.token.as_str());
    let (mut gateway, _) = s.gateway(&owner.token).await;
    let pretended = pretend(false).await;
    let github = GitHub::at(&pretended.api, "me/nerve", Some(" right\n"));

    // Nothing yet.
    check(&s.state, Some(&github)).await.unwrap();
    assert_eq!(s.get("/api/updates/latest", token).await.0, 404);

    let first = release(&key, "0.2.0", PROTOCOL_VERSION);
    *pretended.latest.lock().unwrap() = Some(first.path().to_owned());
    check(&s.state, Some(&github)).await.unwrap();
    let released = |event: &ServerEvent| matches!(event, ServerEvent::AppReleased { version } if version == "0.2.0");
    gateway.expect(released).await;

    let (status, latest) = s.get("/api/updates/latest", token).await;
    assert_eq!(status, 200);
    let signed: SignedRelease = serde_json::from_value(latest).unwrap();
    let opened = key.public().open(&signed).unwrap();
    assert_eq!(opened.version, Version::new(0, 2, 0));
    let path = "/api/updates/0.2.0/windows-x64";
    let (status, packed) = s.download(path, &owner.token).await;
    assert_eq!(status, 200);
    opened.files["windows-x64"].check(&packed).unwrap();

    // Only members, and only what there is.
    assert_eq!(s.get("/api/updates/latest", None).await.0, 401);
    assert_eq!(s.get(path, None).await.0, 401);
    for wrong in ["0.2.0/amiga", "0.1.0/windows-x64", "0.2.0/..%2fupdate.json"] {
        let path = format!("/api/updates/{wrong}");
        assert_eq!(s.get(&path, token).await.0, 404, "{wrong}");
    }

    // The same again is no news, and isn't downloaded again.
    let fetched = pretended.fetched.lock().unwrap().len();
    check(&s.state, Some(&github)).await.unwrap();
    let released = |event: &ServerEvent| matches!(event, ServerEvent::AppReleased { .. });
    gateway
        .expect_none(Duration::from_millis(200), released)
        .await;
    assert_eq!(pretended.fetched.lock().unwrap().len(), fetched + 1);

    // The next one replaces it.
    let second = release(&key, "0.10.0", PROTOCOL_VERSION);
    *pretended.latest.lock().unwrap() = Some(second.path().to_owned());
    check(&s.state, Some(&github)).await.unwrap();
    assert!(
        matches!(gateway.expect(released).await, ServerEvent::AppReleased { version } if version == "0.10.0")
    );
    let there = [
        "nerve-0.10.0-linux-x64.gz",
        "nerve-0.10.0-windows-x64.gz",
        UPDATE_FILE,
    ];
    assert_eq!(names(&folder), there);

    // An older one doesn't.
    *pretended.latest.lock().unwrap() = Some(first.path().to_owned());
    check(&s.state, Some(&github)).await.unwrap();
    assert_eq!(names(&folder), there);
}

#[tokio::test]
async fn only_what_is_signed_and_fits_is_handed_out() {
    let key = SecretKey::new().unwrap();
    let data = tempfile::tempdir().unwrap();
    let updates = Updates::of(data.path().join("updates"), key.public(), 1000);
    let s = common::start_with(|state| state.with_updates(updates)).await;
    let owner = s.owner().await;
    let pretended = pretend(false).await;
    let github = GitHub::at(&pretended.api, "me/nerve", Some("right"));
    let offer = async |folder: &Path| {
        *pretended.latest.lock().unwrap() = Some(folder.to_owned());
        let result = check(&s.state, Some(&github)).await;
        let handed_out = s.get("/api/updates/latest", Some(&owner.token)).await.0 == 200;
        assert!(!handed_out);
        format!("{:#}", result.unwrap_err())
    };

    let stranger = SecretKey::new().unwrap();
    let forged = release(&stranger, "0.2.0", PROTOCOL_VERSION);
    assert!(offer(forged.path()).await.contains("isn't signed by Nerve"));

    let future = release(&key, "0.2.0", PROTOCOL_VERSION + 1);
    assert!(
        offer(future.path())
            .await
            .contains("install its nerve-server first")
    );

    let damaged = release(&key, "0.2.0", PROTOCOL_VERSION);
    let file = damaged.path().join("nerve-0.2.0-linux-x64.gz");
    let mut packed = std::fs::read(&file).unwrap();
    packed[500] ^= 1;
    std::fs::write(&file, packed).unwrap();
    assert!(offer(damaged.path()).await.contains("damaged"));

    let wrong = GitHub::at(&pretended.api, "me/nerve", Some("wrong"));
    let why = check(&s.state, Some(&wrong)).await.unwrap_err();
    assert!(
        why.to_string().contains("doesn't accept the token"),
        "{why:#}"
    );
}

#[tokio::test]
async fn a_public_repository_needs_no_token() {
    let key = SecretKey::new().unwrap();
    let data = tempfile::tempdir().unwrap();
    let updates = Updates::of(data.path().join("updates"), key.public(), 1000);
    let s = common::start_with(|state| state.with_updates(updates)).await;
    let owner = s.owner().await;
    let pretended = pretend(true).await;
    let release = release(&key, "0.2.0", PROTOCOL_VERSION);
    *pretended.latest.lock().unwrap() = Some(release.path().to_owned());

    // An empty one is what an unset variable in a script gives.
    for token in [None, Some(""), Some(" \n")] {
        let github = GitHub::at(&pretended.api, "me/nerve", token);
        check(&s.state, Some(&github)).await.unwrap();
    }
    let path = "/api/updates/0.2.0/windows-x64";
    assert_eq!(s.download(path, &owner.token).await.0, 200);
}

#[tokio::test]
async fn files_can_be_put_into_the_folder_by_hand() {
    let key = SecretKey::new().unwrap();
    let release = release(&key, "0.2.0", PROTOCOL_VERSION);
    let file = release.path().join("nerve-0.2.0-linux-x64.gz");
    let half_copied = std::fs::read(&file).unwrap();
    std::fs::write(&file, &half_copied[..1000]).unwrap();

    let updates = Updates::of(release.path().to_owned(), key.public(), 1000);
    let s = common::start_with(|state| state.with_updates(updates)).await;
    let owner = s.owner().await;
    check(&s.state, None).await.unwrap_err();
    std::fs::write(&file, half_copied).unwrap();
    check(&s.state, None).await.unwrap();
    let (status, _) = s.get("/api/updates/latest", Some(&owner.token)).await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn downloads_leave_room_for_streams() {
    let key = SecretKey::new().unwrap();
    let release = release(&key, "0.2.0", PROTOCOL_VERSION);
    let updates = Updates::of(release.path().to_owned(), key.public(), 4);
    let s = common::start_with(|state| state.with_updates(updates)).await;
    let owner = s.owner().await;
    check(&s.state, None).await.unwrap();
    let since = Instant::now();
    let (windows, linux) = tokio::join!(
        s.download("/api/updates/0.2.0/windows-x64", &owner.token),
        s.download("/api/updates/0.2.0/linux-x64", &owner.token),
    );
    let mbit = (windows.1.len() + linux.1.len()) as f64 * 8. / 1e6 / since.elapsed().as_secs_f64();
    println!("two downloads at once: {mbit:.1} Mbit/s of 4 allowed");
    assert!((3.0..4.5).contains(&mbit), "{mbit} Mbit/s");
}
