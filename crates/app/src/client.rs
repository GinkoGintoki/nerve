//! Talking to a Nerve server: the HTTP API and the live gateway.
//!
//! Everything here runs on Tokio and knows nothing about the UI, so it is
//! tested directly against a real server (tests/client.rs, tests/encryption.rs).

use std::fmt;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt, stream};
use nerve_proto::{
    ApiError, AuthResponse, Channel, ChannelId, ChannelKind, ClientEvent, CreateChannelRequest,
    CreateInviteRequest, CreateMessageRequest, Invite, InvitePreview, LoginRequest, Message,
    MessageId, PICTURE_MAX_BYTES, Picture, PictureId, RegisterRequest, ServerEvent, ServerInfo,
    SignedRelease, UpdateChannelRequest, User, UserId, close_code,
};
use nerve_tls::rustls::ClientConfig;
use nerve_tls::rustls::pki_types::ServerName;
use nerve_tls::{Identity, Refused};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

/// Why a request failed, worded for people.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// The server answered with an error; `message` is meant to be shown.
    Api {
        status: u16,
        code: String,
        message: String,
    },
    /// The server couldn't be reached or answered with something unexpected.
    Network(String),
    /// The address typed in isn't usable.
    BadAddress(String),
    /// Something answered, but not (surely) the right server. It got nothing.
    Refused(Refused),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::Api { message, .. } => f.write_str(message),
            ClientError::Network(detail) => write!(f, "can't reach the server ({detail})"),
            ClientError::BadAddress(detail) => f.write_str(detail),
            ClientError::Refused(why) => why.fmt(f),
        }
    }
}

impl std::error::Error for ClientError {}

impl ClientError {
    pub fn code(&self) -> Option<&str> {
        match self {
            ClientError::Api { code, .. } => Some(code),
            _ => None,
        }
    }
}

/// Turn what someone typed ("myhost:7878", "http://1.2.3.4:7878/") into a
/// base URL like `https://myhost:7878`. Everything is encrypted, whatever was
/// typed or saved by an older version, unless it stays on this computer.
pub fn normalize_server(input: &str) -> Result<String, ClientError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(ClientError::BadAddress("enter the server address".into()));
    }
    let (encrypted, rest) = match trimmed.split_once("://") {
        Some(("http", rest)) => (false, rest),
        Some(("https", rest)) => (true, rest),
        Some(_) => {
            return Err(ClientError::BadAddress(
                "the address must start with http:// or https://".into(),
            ));
        }
        None => (false, trimmed),
    };
    // Drop any path; the API lives at /api.
    let host = rest.split('/').next().unwrap_or("");
    // `127.0.0.1:x@nerve.example` would be nerve.example, not this computer.
    if host.is_empty() || host.contains(|c: char| c.is_whitespace() || c == '@') {
        return Err(ClientError::BadAddress(
            "that doesn't look like an address".into(),
        ));
    }
    let name = host_name(host);
    let here = name.eq_ignore_ascii_case("localhost")
        || name
            .parse()
            .is_ok_and(|ip: IpAddr| ip.to_canonical().is_loopback());
    let scheme = if here && !encrypted { "http" } else { "https" };
    Ok(format!("{scheme}://{host}"))
}

/// A name or IP address without brackets or port.
fn host_name(host: &str) -> &str {
    match host.strip_prefix('[').and_then(|r| r.split_once(']')) {
        Some((ipv6, _)) => ipv6,
        None => host.split(':').next().unwrap_or(host),
    }
}

/// HTTP API client. Cheap to clone.
#[derive(Clone)]
pub struct Api {
    http: reqwest::Client,
    base: String,
    token: Option<String>,
    identity: Option<Identity>,
    tls: Arc<ClientConfig>,
}

impl fmt::Debug for Api {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Api").field("base", &self.base).finish()
    }
}

/// How far an upload has come.
#[derive(Debug, Default)]
pub struct Progress {
    sent: AtomicU64,
    gentle: AtomicBool,
}

/// How much of the connection an upload takes while you share a screen, in
/// bytes a second. Your viewers need the rest.
const GENTLY: f64 = 4e6 / 8.;

impl Progress {
    /// In bytes, over all uploads that use this.
    pub fn sent(&self) -> u64 {
        self.sent.load(Ordering::Relaxed)
    }

    /// Leave most of the connection to others from now on, or don't.
    pub fn go_gently(&self, gently: bool) {
        self.gentle.store(gently, Ordering::Relaxed);
    }
}

/// Which file of a picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Copy {
    /// As it was sent.
    Whole,
    /// For the chat.
    Small,
}

/// Which page of a channel's history to fetch.
#[derive(Debug, Clone, Copy)]
pub enum Page {
    Latest,
    Before(MessageId),
    After(MessageId),
}

pub const PAGE_SIZE: u32 = 50;

impl Api {
    /// For a server that this computer doesn't know: only one with a
    /// certificate from an authority will do, or one on this computer.
    pub fn new(server: &str) -> Result<Self, ClientError> {
        Self::known(server, None)
    }

    /// For the server with this identity and no other.
    pub fn known(server: &str, identity: Option<Identity>) -> Result<Self, ClientError> {
        let tls = nerve_tls::client_config(identity.clone());
        Self::through(server, identity, tls)
    }

    fn through(
        server: &str,
        identity: Option<Identity>,
        tls: Arc<ClientConfig>,
    ) -> Result<Self, ClientError> {
        let base = normalize_server(server)?;
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(20))
            .tls_backend_preconfigured(ClientConfig::clone(&tls))
            // The API never sends anyone elsewhere.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| ClientError::Network(e.to_string()))?;
        Ok(Self {
            http,
            base,
            token: None,
            identity,
            tls,
        })
    }

    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// Who the server has to be, if that was said.
    pub fn identity(&self) -> Option<&Identity> {
        self.identity.as_ref()
    }

    /// The server's name or IP address alone, without brackets or port.
    pub fn host(&self) -> &str {
        host_name(self.base.split_once("://").map_or("", |(_, rest)| rest))
    }

    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    /// The gateway address for this server (`wss://…/api/gateway`).
    pub fn gateway_url(&self) -> GatewayUrl {
        let (tls, host) = match self.base.strip_prefix("https://") {
            Some(host) => (Some(self.tls.clone()), host),
            None => (None, self.base.trim_start_matches("http://")),
        };
        GatewayUrl {
            host: host.to_owned(),
            tls,
        }
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&(impl Serialize + ?Sized)>,
    ) -> Result<T, ClientError> {
        let mut request = self.request(method, path);
        if let Some(body) = body {
            request = request.json(body);
        }
        let bytes = Self::reply(request).await?;
        let bytes = if bytes.is_empty() {
            &b"null"[..]
        } else {
            &bytes
        };
        serde_json::from_slice(bytes)
            .map_err(|_| ClientError::Network("unexpected reply; is this a Nerve server?".into()))
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let request = self
            .http
            .request(method, format!("{}/api{path}", self.base));
        match &self.token {
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    }

    /// The whole body of a good reply.
    async fn reply(request: reqwest::RequestBuilder) -> Result<Vec<u8>, ClientError> {
        Self::content(request.send().await.map_err(failed)?).await
    }

    async fn content(response: reqwest::Response) -> Result<Vec<u8>, ClientError> {
        let status = response.status();
        let bytes = response.bytes().await.map_err(failed)?;
        if status.is_success() {
            Ok(bytes.into())
        } else {
            Err(match serde_json::from_slice::<ApiError>(&bytes) {
                Ok(error) => ClientError::Api {
                    status: status.as_u16(),
                    code: error.code,
                    message: error.message,
                },
                Err(_) => ClientError::Network(format!("HTTP {status}; is this a Nerve server?")),
            })
        }
    }

    pub async fn info(&self) -> Result<ServerInfo, ClientError> {
        self.call(reqwest::Method::GET, "/info", None::<&()>).await
    }

    pub async fn login(&self, username: &str, password: &str) -> Result<AuthResponse, ClientError> {
        let body = LoginRequest {
            username: username.trim().to_lowercase(),
            password: password.to_owned(),
        };
        self.call(reqwest::Method::POST, "/auth/login", Some(&body))
            .await
    }

    pub async fn register(
        &self,
        invite: &str,
        username: &str,
        display_name: Option<&str>,
        password: &str,
    ) -> Result<AuthResponse, ClientError> {
        let body = RegisterRequest {
            invite: invite.trim().to_owned(),
            username: username.trim().to_lowercase(),
            display_name: display_name
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .map(str::to_owned),
            password: password.to_owned(),
        };
        self.call(reqwest::Method::POST, "/auth/register", Some(&body))
            .await
    }

    /// Create an account with an invite. Also says how to reach the server from
    /// now on, for that may be another way than the invite knows: with a web
    /// server in front of Nerve (Caddy, for example), a domain name answers
    /// with that one's certificate instead of Nerve's own.
    pub async fn join(
        self,
        invite: &str,
        username: &str,
        display_name: Option<&str>,
        password: &str,
    ) -> (Self, Result<AuthResponse, ClientError>) {
        let by_name = self.by_name();
        self.join_or(by_name, invite, username, display_name, password)
            .await
    }

    async fn join_or(
        self,
        by_name: Option<Self>,
        invite: &str,
        username: &str,
        display_name: Option<&str>,
        password: &str,
    ) -> (Self, Result<AuthResponse, ClientError>) {
        let reply = self.register(invite, username, display_name, password);
        let reply = reply.await;
        // What this computer remembers from before is another matter: a person
        // has to decide then.
        let invited = nerve_tls::read_invite(invite).is_ok_and(|(_, said)| said.is_some());
        let (Err(ClientError::Refused(Refused::Changed(_))), true, Some(by_name)) =
            (&reply, invited, by_name)
        else {
            return (self, reply);
        };
        // The one that answered got nothing, and won't now, unless an authority
        // vouches for the name that was typed in.
        match by_name
            .register(invite, username, display_name, password)
            .await
        {
            Err(ClientError::Refused(Refused::Unknown(_))) => (self, reply),
            better => (by_name, better),
        }
    }

    /// The same server, known as a browser would know it. Only with a domain
    /// name: whoever has an IP address now may not be who had it before.
    fn by_name(&self) -> Option<Self> {
        let name = ServerName::try_from(self.host()).ok()?;
        matches!(name, ServerName::DnsName(_))
            .then(|| Self::new(&self.base).ok())
            .flatten()
    }

    pub async fn logout(&self) -> Result<(), ClientError> {
        self.call::<serde_json::Value>(reqwest::Method::POST, "/auth/logout", None::<&()>)
            .await
            .map(drop)
    }

    pub async fn me(&self) -> Result<User, ClientError> {
        self.call(reqwest::Method::GET, "/users/me", None::<&()>)
            .await
    }

    /// Show this picture (from [`crate::avatar::from_file`]) to everyone
    /// instead of your animal, or the animal again.
    pub async fn set_avatar(&self, picture: Option<Vec<u8>>) -> Result<User, ClientError> {
        let path = "/users/me/avatar";
        let request = match picture {
            Some(picture) => self.request(reqwest::Method::PUT, path).body(picture),
            None => self.request(reqwest::Method::DELETE, path),
        };
        match Self::reply(request).await {
            Ok(user) => serde_json::from_slice(&user)
                .map_err(|_| ClientError::Network("unexpected reply".into())),
            Err(err) => Err(too_old(err)),
        }
    }

    /// The picture that [`User::avatar`] names.
    pub async fn avatar(&self, user: UserId, name: &str) -> Result<Vec<u8>, ClientError> {
        let path = format!("/users/{user}/avatar/{name}");
        Self::reply(self.request(reqwest::Method::GET, &path)).await
    }

    pub async fn preview_invite(&self, code: &str) -> Result<InvitePreview, ClientError> {
        self.call(
            reqwest::Method::GET,
            &format!("/invites/{}", code.trim()),
            None::<&()>,
        )
        .await
    }

    pub async fn create_invite(&self) -> Result<Invite, ClientError> {
        let body = CreateInviteRequest {
            max_uses: Some(1),
            expires_in_secs: Some(7 * 24 * 3600),
        };
        self.call(reqwest::Method::POST, "/invites", Some(&body))
            .await
    }

    /// A new invite as it goes to a friend, whose app will know the server by it.
    pub async fn invite_text(&self) -> Result<String, ClientError> {
        let identity = match &self.identity {
            Some(identity) => Some(identity.clone()),
            // Nobody is in between on this computer: the server may say it.
            None if self.base.starts_with("http://") => {
                let said = self.info().await?.identity;
                said.and_then(|identity| identity.parse().ok())
            }
            // Friends' apps will trust the same authority as this one.
            None => None,
        };
        let invite = self.create_invite().await?;
        Ok(nerve_tls::invite_text(&invite.code, identity.as_ref()))
    }

    pub async fn messages(
        &self,
        channel: ChannelId,
        page: Page,
    ) -> Result<Vec<Message>, ClientError> {
        let query = match page {
            Page::Latest => String::new(),
            Page::Before(id) => format!("&before={id}"),
            Page::After(id) => format!("&after={id}"),
        };
        self.call(
            reqwest::Method::GET,
            &format!("/channels/{channel}/messages?limit={PAGE_SIZE}{query}"),
            None::<&()>,
        )
        .await
    }

    pub async fn send_message(
        &self,
        channel: ChannelId,
        content: &str,
        nonce: &str,
    ) -> Result<Message, ClientError> {
        self.send_with_pictures(channel, content, Vec::new(), nonce)
            .await
    }

    /// `pictures` were uploaded before with [`Api::upload_picture`].
    pub async fn send_with_pictures(
        &self,
        channel: ChannelId,
        content: &str,
        pictures: Vec<PictureId>,
        nonce: &str,
    ) -> Result<Message, ClientError> {
        let body = CreateMessageRequest {
            content: content.to_owned(),
            pictures,
            reply_to: None,
            nonce: Some(nonce.to_owned()),
        };
        self.call(
            reqwest::Method::POST,
            &format!("/channels/{channel}/messages"),
            Some(&body),
        )
        .await
    }

    pub async fn upload_picture(
        &self,
        name: &str,
        content: Arc<[u8]>,
        progress: &Arc<Progress>,
    ) -> Result<Picture, ClientError> {
        let mut path = reqwest::Url::parse("http://x/pictures").expect("an address");
        path.query_pairs_mut().append_pair("name", name);
        let path = format!("/pictures?{}", path.query().unwrap_or_default());
        let picture = self
            .upload(reqwest::Method::POST, &path, content, progress)
            .await
            .map_err(too_old)?;
        serde_json::from_slice(&picture)
            .map_err(|_| ClientError::Network("unexpected reply".into()))
    }

    /// A smaller copy for the chat, before the message is sent.
    pub async fn upload_small_picture(
        &self,
        id: &str,
        content: Arc<[u8]>,
        progress: &Arc<Progress>,
    ) -> Result<(), ClientError> {
        let path = format!("/pictures/{id}/small");
        self.upload(reqwest::Method::PUT, &path, content, progress)
            .await
            .map(drop)
    }

    /// As slow as the connection is, but not without end.
    async fn upload(
        &self,
        method: reqwest::Method,
        path: &str,
        content: Arc<[u8]>,
        progress: &Arc<Progress>,
    ) -> Result<Vec<u8>, ClientError> {
        const PIECE: usize = 16 * 1024;
        const STALLED: Duration = Duration::from_secs(30);
        let size = content.len();
        let start = (content, 0, progress.clone());
        let pieces = stream::unfold(start, |(content, from, progress)| async move {
            if from == content.len() {
                return None;
            }
            let piece = content[from..content.len().min(from + PIECE)].to_vec();
            if progress.gentle.load(Ordering::Relaxed) {
                let pause = Duration::from_secs_f64(piece.len() as f64 / GENTLY);
                tokio::time::sleep(pause).await;
            }
            let more = piece.len();
            progress.sent.fetch_add(more as u64, Ordering::Relaxed);
            Some((
                Ok::<_, std::io::Error>(piece),
                (content, from + more, progress),
            ))
        });
        let request = self
            .request(method, path)
            .timeout(Duration::from_secs(3600))
            .header(reqwest::header::CONTENT_LENGTH, size)
            .body(reqwest::Body::wrap_stream(pieces));
        let mut reply = std::pin::pin!(Self::reply(request));
        loop {
            let before = progress.sent();
            match tokio::time::timeout(STALLED, &mut reply).await {
                Ok(reply) => return reply,
                Err(_) if progress.sent() == before => {
                    return Err(ClientError::Network("the upload stalled".into()));
                }
                Err(_) => {}
            }
        }
    }

    /// It won't be sent after all.
    pub async fn forget_picture(&self, id: &str) -> Result<(), ClientError> {
        let path = format!("/pictures/{id}");
        Self::reply(self.request(reqwest::Method::DELETE, &path))
            .await
            .map(drop)
    }

    pub async fn picture(&self, id: &str, copy: Copy) -> Result<Vec<u8>, ClientError> {
        let path = match copy {
            Copy::Whole => format!("/pictures/{id}"),
            Copy::Small => format!("/pictures/{id}/small"),
        };
        let request = self
            .request(reqwest::Method::GET, &path)
            .timeout(Duration::from_secs(3600));
        Self::download(request, PICTURE_MAX_BYTES as u64).await
    }

    pub async fn delete_message(&self, id: MessageId) -> Result<(), ClientError> {
        self.call::<serde_json::Value>(
            reqwest::Method::DELETE,
            &format!("/messages/{id}"),
            None::<&()>,
        )
        .await
        .map(drop)
    }

    pub async fn create_channel(
        &self,
        name: &str,
        kind: ChannelKind,
    ) -> Result<Channel, ClientError> {
        let body = CreateChannelRequest {
            name: name.trim().to_owned(),
            kind,
        };
        self.call(reqwest::Method::POST, "/channels", Some(&body))
            .await
    }

    pub async fn rename_channel(&self, id: ChannelId, name: &str) -> Result<Channel, ClientError> {
        let body = UpdateChannelRequest {
            name: Some(name.trim().to_owned()),
            position: None,
        };
        let path = format!("/channels/{id}");
        self.call(reqwest::Method::PATCH, &path, Some(&body)).await
    }

    /// With all its messages.
    pub async fn delete_channel(&self, id: ChannelId) -> Result<(), ClientError> {
        let path = format!("/channels/{id}");
        self.call::<serde_json::Value>(reqwest::Method::DELETE, &path, None::<&()>)
            .await
            .map(drop)
    }

    /// The newest app the server hands out, if any.
    pub async fn latest_release(&self) -> Result<Option<SignedRelease>, ClientError> {
        let latest = self.call(reqwest::Method::GET, "/updates/latest", None::<&()>);
        match latest.await {
            Ok(release) => Ok(Some(release)),
            // It has none, or is itself from before there were any.
            Err(ClientError::Api { status: 404, .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// The packed app of that release for one kind of computer, which has
    /// `size` bytes. As slow as the server likes, but never without end.
    pub async fn release_file(
        &self,
        version: &str,
        platform: &str,
        size: u64,
    ) -> Result<Vec<u8>, ClientError> {
        let path = format!("/updates/{version}/{platform}");
        let request = self
            .request(reqwest::Method::GET, &path)
            .timeout(Duration::from_secs(2 * 3600));
        Self::download(request, size).await
    }

    /// At most `most` bytes, for as long as something still comes.
    async fn download(request: reqwest::RequestBuilder, most: u64) -> Result<Vec<u8>, ClientError> {
        const STALLED: Duration = Duration::from_secs(60);
        let mut reply = request.send().await.map_err(failed)?;
        if !reply.status().is_success() {
            return Self::content(reply).await;
        }
        let mut content = Vec::new();
        loop {
            let piece = tokio::time::timeout(STALLED, reply.chunk())
                .await
                .map_err(|_| ClientError::Network("the download stalled".into()))?;
            let Some(piece) = piece.map_err(failed)? else {
                return Ok(content);
            };
            content.extend_from_slice(&piece);
            if content.len() as u64 > most {
                return Err(ClientError::Network("more than was announced".into()));
            }
        }
    }
}

/// If the server doesn't know what was asked for: it's from before that.
fn too_old(err: ClientError) -> ClientError {
    match err {
        ClientError::Api {
            status: 404, code, ..
        } => ClientError::Api {
            status: 404,
            code,
            message: "this Nerve server is too old for that and needs an update".into(),
        },
        err => err,
    }
}

fn failed(e: reqwest::Error) -> ClientError {
    match nerve_tls::refused(&e) {
        Some(why) => ClientError::Refused(why),
        None => ClientError::Network(short_error(&e)),
    }
}

fn short_error(e: &reqwest::Error) -> String {
    if e.is_connect() {
        "connection refused or no route".into()
    } else if e.is_timeout() {
        "timed out".into()
    } else {
        e.to_string()
    }
}

/// A random token for matching a sent message with its echo.
pub fn new_nonce() -> String {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).expect("OS random source");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What the gateway connection reports to the app.
#[derive(Debug, Clone, PartialEq)]
pub enum GatewayUpdate {
    /// Trying to (re)connect; `attempt` starts at 1.
    Connecting {
        attempt: u32,
    },
    Event(Box<ServerEvent>),
    /// The connection dropped; it will retry in `retry_in`.
    Disconnected {
        reason: String,
        retry_in: Duration,
    },
    /// The session is no longer valid (logged out elsewhere or expired).
    /// The gateway stops; sign in again.
    Unauthorized,
    /// This computer doesn't know the server (yet). The gateway stops; a
    /// person has to decide while signing in.
    Unknown(Identity),
}

/// Where the gateway is, and how to know that it's the right one.
#[derive(Clone)]
pub struct GatewayUrl {
    /// With the port, if it isn't the usual one.
    host: String,
    /// `None` if nothing is encrypted.
    tls: Option<Arc<ClientConfig>>,
}

impl fmt::Display for GatewayUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let scheme = if self.tls.is_some() { "wss" } else { "ws" };
        write!(f, "{scheme}://{}/api/gateway", self.host)
    }
}

trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

impl GatewayUrl {
    async fn connect(&self) -> std::io::Result<Box<dyn Stream>> {
        let name = host_name(&self.host);
        let has_port = self.host.len() > name.len() && !self.host.ends_with(']');
        let stream = if has_port {
            TcpStream::connect(&self.host).await?
        } else {
            let usual = if self.tls.is_some() { 443 } else { 80 };
            TcpStream::connect((name, usual)).await?
        };
        stream.set_nodelay(true)?;
        let Some(tls) = &self.tls else {
            return Ok(Box::new(stream));
        };
        let name = ServerName::try_from(name.to_owned()).map_err(std::io::Error::other)?;
        let stream = TlsConnector::from(tls.clone()).connect(name, stream);
        Ok(Box::new(stream.await?))
    }
}

/// Handle to a running gateway connection. Dropping it closes the connection.
pub struct Gateway {
    outgoing: mpsc::UnboundedSender<ClientEvent>,
}

impl Gateway {
    /// Connect in the background on the given Tokio runtime, reconnecting
    /// with backoff until the handle is dropped or the session is rejected.
    pub fn spawn(
        runtime: &tokio::runtime::Handle,
        url: GatewayUrl,
        token: String,
    ) -> (Gateway, mpsc::UnboundedReceiver<GatewayUpdate>) {
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let (update_tx, update_rx) = mpsc::unbounded_channel();
        runtime.spawn(run_gateway(url, token, out_rx, update_tx));
        (Gateway { outgoing: out_tx }, update_rx)
    }

    pub fn send(&self, event: ClientEvent) {
        let _ = self.outgoing.send(event);
    }
}

/// Wait before reconnect attempt `n` (1-based): 1, 2, 4, 8, 15, 15… seconds.
pub fn backoff(attempt: u32) -> Duration {
    Duration::from_secs((1u64 << attempt.saturating_sub(1).min(4)).min(15))
}

enum SessionEnd {
    /// The app dropped its handle; stop quietly.
    Closed,
    Unauthorized,
    Unknown(Identity),
    Lost(String),
}

async fn run_gateway(
    url: GatewayUrl,
    token: String,
    mut outgoing: mpsc::UnboundedReceiver<ClientEvent>,
    updates: mpsc::UnboundedSender<GatewayUpdate>,
) {
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        if updates.send(GatewayUpdate::Connecting { attempt }).is_err() {
            return;
        }
        let end = session(&url, &token, &mut outgoing, &updates, &mut attempt).await;
        let reason = match end {
            SessionEnd::Closed => return,
            SessionEnd::Unauthorized => {
                let _ = updates.send(GatewayUpdate::Unauthorized);
                return;
            }
            SessionEnd::Unknown(identity) => {
                let _ = updates.send(GatewayUpdate::Unknown(identity));
                return;
            }
            SessionEnd::Lost(reason) => reason,
        };
        let retry_in = backoff(attempt);
        if updates
            .send(GatewayUpdate::Disconnected { reason, retry_in })
            .is_err()
        {
            return;
        }
        // Wait, but stop at once if the app lets go of the gateway meanwhile.
        tokio::select! {
            () = tokio::time::sleep(retry_in) => {}
            () = updates.closed() => return,
        }
    }
}

async fn session(
    url: &GatewayUrl,
    token: &str,
    outgoing: &mut mpsc::UnboundedReceiver<ClientEvent>,
    updates: &mpsc::UnboundedSender<GatewayUpdate>,
    attempt: &mut u32,
) -> SessionEnd {
    let connect = async {
        let stream = url.connect().await.map_err(|e| {
            match nerve_tls::refused(&e) {
                Some(Refused::Unknown(identity)) => SessionEnd::Unknown(identity),
                // Such as a hotel's Wi-Fi that wants a sign-in first: it may pass.
                Some(why) => SessionEnd::Lost(why.to_string()),
                None => SessionEnd::Lost(e.to_string()),
            }
        })?;
        tokio_tungstenite::client_async(url.to_string(), stream)
            .await
            .map_err(|e| SessionEnd::Lost(e.to_string()))
    };
    let mut socket = match tokio::time::timeout(Duration::from_secs(10), connect).await {
        Ok(Ok((socket, _))) => socket,
        Ok(Err(end)) => return end,
        Err(_) => return SessionEnd::Lost("connection timed out".into()),
    };
    let identify = ClientEvent::Identify {
        token: token.to_owned(),
    };
    let json = serde_json::to_string(&identify).expect("events serialize");
    if let Err(e) = socket.send(WsMessage::text(json)).await {
        return SessionEnd::Lost(e.to_string());
    }

    loop {
        tokio::select! {
            frame = socket.next() => match frame {
                Some(Ok(WsMessage::Text(text))) => {
                    let event = match serde_json::from_str::<ServerEvent>(&text) {
                        Ok(event) => event,
                        // Newer server, unknown event: skip it.
                        Err(_) => continue,
                    };
                    if matches!(event, ServerEvent::Ready { .. }) {
                        *attempt = 0;
                    }
                    if updates.send(GatewayUpdate::Event(Box::new(event))).is_err() {
                        let _ = socket.close(None).await;
                        return SessionEnd::Closed;
                    }
                }
                Some(Ok(WsMessage::Close(frame))) => {
                    return match frame {
                        Some(f) if f.code == CloseCode::Library(close_code::UNAUTHORIZED) => {
                            SessionEnd::Unauthorized
                        }
                        Some(f) => SessionEnd::Lost(format!("server closed the connection ({})", f.reason)),
                        None => SessionEnd::Lost("server closed the connection".into()),
                    };
                }
                // Pings are answered by the library while reading.
                Some(Ok(_)) => {}
                Some(Err(e)) => return SessionEnd::Lost(e.to_string()),
                None => return SessionEnd::Lost("connection closed".into()),
            },
            event = outgoing.recv() => match event {
                Some(event) => {
                    let json = serde_json::to_string(&event).expect("events serialize");
                    if let Err(e) = socket.send(WsMessage::text(json)).await {
                        return SessionEnd::Lost(e.to_string());
                    }
                }
                None => {
                    let _ = socket.close(None).await;
                    return SessionEnd::Closed;
                }
            },
        }
    }
}

#[cfg(test)]
mod at_a_domain;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_addresses_are_normalized() {
        let ok = |s: &str| normalize_server(s).unwrap();
        assert_eq!(ok("  nerve.example:7878/ "), "https://nerve.example:7878");
        assert_eq!(
            ok("https://nerve.example/some/path"),
            "https://nerve.example"
        );
        assert!(normalize_server("").is_err());
        assert!(normalize_server("ftp://x").is_err());
        assert!(normalize_server("http://").is_err());
    }

    #[test]
    fn everything_is_encrypted_that_leaves_this_computer() {
        let ok = |s: &str| normalize_server(s).unwrap();
        // Also what older versions saved.
        for server in ["192.168.10.3:7878", "nerve.example", "[2001:db8::1]:7878"] {
            assert_eq!(ok(server), format!("https://{server}"));
            assert_eq!(ok(&format!("http://{server}")), format!("https://{server}"));
        }
        for server in ["127.0.0.1:7878", "localhost:7878", "[::1]:7878"] {
            assert_eq!(ok(server), format!("http://{server}"));
            assert_eq!(
                ok(&format!("https://{server}")),
                format!("https://{server}")
            );
        }
        // Only looks like this computer.
        assert_eq!(ok("127.0.0.1.example"), "https://127.0.0.1.example");
        assert_eq!(ok("localhost.example:80"), "https://localhost.example:80");
        assert!(normalize_server("http://127.0.0.1:x@nerve.example").is_err());
    }

    #[test]
    fn gateway_url_follows_the_scheme() {
        let api = Api::new("127.0.0.1:7878").unwrap();
        let url = api.gateway_url().to_string();
        assert_eq!(url, "ws://127.0.0.1:7878/api/gateway");
        let api = Api::new("https://nerve.example").unwrap();
        let url = api.gateway_url().to_string();
        assert_eq!(url, "wss://nerve.example/api/gateway");
    }

    #[test]
    fn host_is_just_the_host() {
        let host = |s: &str| Api::new(s).unwrap().host().to_owned();
        assert_eq!(host("192.168.10.3:7878"), "192.168.10.3");
        assert_eq!(host("https://nerve.example"), "nerve.example");
        assert_eq!(host("http://[::1]:7878"), "::1");
    }

    #[test]
    fn backoff_grows_then_caps() {
        let secs: Vec<u64> = (1..=7).map(|n| backoff(n).as_secs()).collect();
        assert_eq!(secs, [1, 2, 4, 8, 15, 15, 15]);
    }

    #[test]
    fn nonces_are_unique_hex() {
        let a = new_nonce();
        assert_eq!(a.len(), 16);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, new_nonce());
    }
}
