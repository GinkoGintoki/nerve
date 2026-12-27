//! Test harness: a real server on a random port, an HTTP helper and a gateway client.

#![allow(dead_code)] // each test file uses a different subset

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use nerve_proto::{AuthResponse, ClientEvent, ServerEvent};
use nerve_server::{AppState, db::Db};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const WAIT: Duration = Duration::from_secs(5);

pub struct Server {
    pub base: String,
    pub db: Db,
    pub owner_invite: String,
    pub state: AppState,
    http: reqwest::Client,
    _stop: tokio::sync::oneshot::Sender<()>,
}

pub async fn start() -> Server {
    start_with(|state| state).await
}

pub async fn start_with(change: impl FnOnce(AppState) -> AppState) -> Server {
    let db = Db::open_in_memory().unwrap();
    let owner_invite = nerve_server::owner_invite_if_needed(&db)
        .await
        .unwrap()
        .expect("fresh server has an owner invite");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let state = change(AppState::new(db.clone()));
    tokio::spawn(nerve_server::serve(listener, state.clone(), async {
        let _ = stopped.await;
    }));
    Server {
        base: format!("http://{addr}"),
        db,
        owner_invite,
        state,
        http: reqwest::Client::new(),
        _stop: stop,
    }
}

/// Status code and JSON body (`Null` when the body is empty or not JSON).
pub type Reply = (u16, Value);

impl Server {
    pub async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> Reply {
        let mut req = self.http.request(method, format!("{}{path}", self.base));
        if let Some(token) = token {
            req = req.bearer_auth(token);
        }
        if let Some(body) = body {
            req = req.json(&body);
        }
        let res = req.send().await.unwrap();
        let status = res.status().as_u16();
        let text = res.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    /// Status code and body, whatever it is.
    pub async fn download(&self, path: &str, token: &str) -> (u16, Vec<u8>) {
        let request = self.http.get(format!("{}{path}", self.base));
        let reply = request.bearer_auth(token).send().await.unwrap();
        let status = reply.status().as_u16();
        (status, reply.bytes().await.unwrap().to_vec())
    }

    pub async fn get(&self, path: &str, token: Option<&str>) -> Reply {
        self.request(reqwest::Method::GET, path, token, None).await
    }
    pub async fn post(&self, path: &str, token: Option<&str>, body: Value) -> Reply {
        self.request(reqwest::Method::POST, path, token, Some(body))
            .await
    }
    pub async fn patch(&self, path: &str, token: Option<&str>, body: Value) -> Reply {
        self.request(reqwest::Method::PATCH, path, token, Some(body))
            .await
    }
    pub async fn delete(&self, path: &str, token: Option<&str>) -> Reply {
        self.request(reqwest::Method::DELETE, path, token, None)
            .await
    }

    pub async fn register(&self, invite: &str, username: &str) -> Reply {
        self.post(
            "/api/auth/register",
            None,
            json!({ "invite": invite, "username": username, "password": "password123" }),
        )
        .await
    }

    /// Create the owner account with the bootstrap invite.
    pub async fn owner(&self) -> AuthResponse {
        let (status, body) = self.register(&self.owner_invite, "owner").await;
        assert_eq!(status, 201, "{body}");
        serde_json::from_value(body).unwrap()
    }

    /// A fresh unlimited invite code, created by `admin_token`.
    pub async fn invite(&self, admin_token: &str) -> String {
        let (status, body) = self
            .post("/api/invites", Some(admin_token), json!({}))
            .await;
        assert_eq!(status, 201, "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    /// Create a member account via a new invite from `admin_token`.
    pub async fn member(&self, admin_token: &str, username: &str) -> AuthResponse {
        let code = self.invite(admin_token).await;
        let (status, body) = self.register(&code, username).await;
        assert_eq!(status, 201, "{body}");
        serde_json::from_value(body).unwrap()
    }

    /// ID of the default `#general` text channel.
    pub async fn general(&self, token: &str) -> i64 {
        let (_, channels) = self.get("/api/channels", Some(token)).await;
        channels
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["kind"] == "text")
            .unwrap()["id"]
            .as_i64()
            .unwrap()
    }

    pub async fn send_message(&self, token: &str, channel: i64, content: &str) -> Reply {
        self.post(
            &format!("/api/channels/{channel}/messages"),
            Some(token),
            json!({ "content": content }),
        )
        .await
    }

    /// Open the gateway without identifying.
    pub async fn gateway_raw(&self) -> Gateway {
        let url = format!("{}/api/gateway", self.base.replacen("http", "ws", 1));
        let (stream, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        Gateway { stream }
    }

    /// Open the gateway, identify, and return it with the `ready` event.
    pub async fn gateway(&self, token: &str) -> (Gateway, ServerEvent) {
        let mut gw = self.gateway_raw().await;
        gw.send(&ClientEvent::Identify {
            token: token.into(),
        })
        .await;
        let ready = gw.next().await;
        assert!(matches!(ready, ServerEvent::Ready { .. }), "{ready:?}");
        (gw, ready)
    }
}

pub struct Gateway {
    stream: WebSocketStream<MaybeTlsStream<TcpStream>>,
}

pub enum Frame {
    Event(ServerEvent),
    Closed(Option<u16>),
}

impl Gateway {
    pub async fn send(&mut self, event: &ClientEvent) {
        let json = serde_json::to_string(event).unwrap();
        self.stream.send(Message::Text(json.into())).await.unwrap();
    }

    pub async fn send_raw(&mut self, text: &str) {
        self.stream.send(Message::Text(text.into())).await.unwrap();
    }

    /// The next event or close, skipping pings. `None` if nothing arrives within `wait`.
    pub async fn frame(&mut self, wait: Duration) -> Option<Frame> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let msg = tokio::time::timeout_at(deadline, self.stream.next())
                .await
                .ok()?;
            match msg {
                Some(Ok(Message::Text(text))) => {
                    return Some(Frame::Event(serde_json::from_str(&text).unwrap()));
                }
                Some(Ok(Message::Close(frame))) => {
                    return Some(Frame::Closed(frame.map(|f| f.code.into())));
                }
                Some(Ok(_)) => continue,
                Some(Err(_)) | None => return Some(Frame::Closed(None)),
            }
        }
    }

    pub async fn next(&mut self) -> ServerEvent {
        match self.frame(WAIT).await {
            Some(Frame::Event(event)) => event,
            Some(Frame::Closed(code)) => panic!("gateway closed ({code:?})"),
            None => panic!("no event within {WAIT:?}"),
        }
    }

    /// Skip events until one matches `pred`.
    pub async fn expect(&mut self, pred: impl Fn(&ServerEvent) -> bool) -> ServerEvent {
        loop {
            let event = self.next().await;
            if pred(&event) {
                return event;
            }
        }
    }

    /// Like `expect`, for events that may take longer than usual.
    pub async fn wait_for(
        &mut self,
        wait: Duration,
        pred: impl Fn(&ServerEvent) -> bool,
    ) -> ServerEvent {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            match self.frame(left).await {
                Some(Frame::Event(event)) if pred(&event) => return event,
                Some(Frame::Event(_)) => {}
                Some(Frame::Closed(code)) => panic!("gateway closed ({code:?})"),
                None => panic!("not within {wait:?}"),
            }
        }
    }

    /// Assert no event matching `pred` arrives within `wait`.
    pub async fn expect_none(&mut self, wait: Duration, pred: impl Fn(&ServerEvent) -> bool) {
        let deadline = tokio::time::Instant::now() + wait;
        while let Some(Frame::Event(event)) = self
            .frame(deadline.saturating_duration_since(tokio::time::Instant::now()))
            .await
        {
            assert!(!pred(&event), "unexpected event {event:?}");
        }
    }

    pub async fn close_code(&mut self) -> Option<u16> {
        loop {
            match self.frame(WAIT).await {
                Some(Frame::Closed(code)) => return code,
                Some(Frame::Event(_)) => continue,
                None => panic!("gateway not closed within {WAIT:?}"),
            }
        }
    }

    pub async fn close(mut self) {
        let _ = self.stream.close(None).await;
    }
}
