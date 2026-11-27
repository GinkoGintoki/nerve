//! End-to-end API tests: real router, real (in-memory) database.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use nerve_proto::{ApiError, PROTOCOL_VERSION, ServerInfo};
use nerve_server::{AppState, db::Db, router};
use tower::ServiceExt;

fn app() -> axum::Router {
    router(AppState {
        db: Db::open_in_memory().unwrap(),
    })
}

async fn get(path: &str) -> (StatusCode, Vec<u8>) {
    let response = app()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, body.to_vec())
}

#[tokio::test]
async fn health_reports_ok() {
    let (status, body) = get("/api/health").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"ok");
}

#[tokio::test]
async fn info_reports_name_version_and_protocol() {
    let (status, body) = get("/api/info").await;
    assert_eq!(status, StatusCode::OK);
    let info: ServerInfo = serde_json::from_slice(&body).unwrap();
    assert_eq!(info.name, "Nerve");
    assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(info.protocol, PROTOCOL_VERSION);
}

#[tokio::test]
async fn unknown_endpoint_returns_json_error() {
    let (status, body) = get("/api/nope").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let err: ApiError = serde_json::from_slice(&body).unwrap();
    assert_eq!(err.code, "not_found");
}

#[tokio::test]
async fn real_socket_serves_and_shuts_down_gracefully() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let state = AppState {
        db: Db::open_in_memory().unwrap(),
    };
    let server = tokio::spawn(nerve_server::serve(listener, state, async {
        let _ = stopped.await;
    }));

    // Minimal HTTP/1.1 request over a raw socket, so no HTTP client dependency.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
    socket
        .write_all(b"GET /api/health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response = String::new();
    socket.read_to_string(&mut response).await.unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("ok"), "{response}");

    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}
