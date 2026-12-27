//! Encrypted connections: the app's real networking against a real server.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nerve_app::client::{Api, ClientError, Gateway, GatewayUpdate};
use nerve_proto::ServerEvent;
use nerve_server::{AppState, db::Db, tls::Certificate};
use nerve_tls::{Identity, Refused, read_invite};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::UnboundedReceiver;

const WAIT: Duration = Duration::from_secs(5);

struct Server {
    addr: SocketAddr,
    db: Db,
    identity: Identity,
    owner_invite: String,
}

async fn start() -> Server {
    start_on("127.0.0.1:0").await
}

async fn start_on(listen: &str) -> Server {
    let db = Db::open_in_memory().unwrap();
    let owner_invite = nerve_server::owner_invite_if_needed(&db).await.unwrap();
    let listener = TcpListener::bind(listen).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let certificate = Certificate::temporary().unwrap();
    let identity = certificate.identity().clone();
    let state = AppState::new(db.clone()).with_certificate(certificate);
    tokio::spawn(nerve_server::serve(listener, state, std::future::pending()));
    Server {
        addr,
        db,
        identity,
        owner_invite: owner_invite.unwrap(),
    }
}

/// `https://`, or it would be plain on this computer.
fn address(addr: SocketAddr) -> String {
    format!("https://{addr}")
}

impl Server {
    fn api(&self) -> Api {
        Api::known(&address(self.addr), Some(self.identity.clone())).unwrap()
    }

    async fn owner(&self) -> Api {
        let api = self.api();
        let auth = api.register(&self.owner_invite, "ana", None, "password1");
        let token = auth.await.unwrap().token;
        api.with_token(token)
    }

    async fn users(&self) -> i64 {
        self.db
            .call(|c| c.query_row("SELECT count(*) FROM users", [], |row| row.get(0)))
            .await
            .unwrap()
    }
}

fn gateway(api: &Api) -> (Gateway, UnboundedReceiver<GatewayUpdate>) {
    let runtime = tokio::runtime::Handle::current();
    let token = api.token().unwrap_or("none").to_owned();
    Gateway::spawn(&runtime, api.gateway_url(), token)
}

/// What came of the first attempt to connect.
async fn outcome(updates: &mut UnboundedReceiver<GatewayUpdate>) -> GatewayUpdate {
    loop {
        let update = tokio::time::timeout(WAIT, updates.recv()).await;
        match update.expect("an update in time").expect("one more") {
            GatewayUpdate::Connecting { .. } => {}
            update => return update,
        }
    }
}

/// Someone in between who writes down everything, in both directions.
async fn listen_in(target: SocketAddr) -> (SocketAddr, Arc<Mutex<Vec<u8>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let heard: Arc<Mutex<Vec<u8>>> = Arc::default();
    let notes = heard.clone();
    tokio::spawn(async move {
        while let Ok((app, _)) = listener.accept().await {
            let server = TcpStream::connect(target).await.unwrap();
            let (app, server) = (app.into_split(), server.into_split());
            for (mut from, mut to) in [(app.0, server.1), (server.0, app.1)] {
                let notes = notes.clone();
                tokio::spawn(async move {
                    let mut piece = [0; 4096];
                    while let Ok(n @ 1..) = from.read(&mut piece).await {
                        notes.lock().unwrap().extend_from_slice(&piece[..n]);
                        if to.write_all(&piece[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        }
    });
    (addr, heard)
}

/// Signs in, connects and sends a message; what of it could be overheard.
async fn overheard(server: &Server, scheme: &str) -> Vec<&'static str> {
    let owner = server.owner().await;
    let (addr, heard) = listen_in(server.addr).await;
    let at = format!("{scheme}://{addr}");
    let api = Api::known(&at, Some(server.identity.clone())).unwrap();
    let auth = api.login("ana", "password1").await.unwrap();
    let api = api.with_token(auth.token.clone());
    let (_gateway, mut updates) = gateway(&api);
    let GatewayUpdate::Event(ready) = outcome(&mut updates).await else {
        panic!("not connected");
    };
    let ServerEvent::Ready { channels, .. } = *ready else {
        panic!("not ready");
    };
    let channel = channels.iter().find(|c| c.name == "general").unwrap().id;
    api.send_message(channel, "a secret plan", "n1")
        .await
        .unwrap();
    // It comes back as an event, too.
    outcome(&mut updates).await;
    drop(owner);
    let heard = heard.lock().unwrap();
    assert!(heard.len() > 500, "nothing went through here");
    [
        ("password", "password1"),
        ("token", &auth.token),
        ("message", "a secret plan"),
    ]
    .into_iter()
    .filter(|(_, secret)| heard.windows(secret.len()).any(|w| w == secret.as_bytes()))
    .map(|(what, _)| what)
    .collect()
}

#[tokio::test]
async fn nobody_in_between_can_read_along() {
    assert_eq!(overheard(&start().await, "https").await, [""; 0]);
    // The same without encryption, to know that this test would notice.
    let plain = overheard(&start().await, "http").await;
    assert_eq!(plain, ["password", "token", "message"]);
}

#[tokio::test]
async fn an_invite_is_enough_to_know_the_server() {
    let server = start().await;
    let owner = server.owner().await;
    let invite = owner.invite_text().await.unwrap();
    let (_, identity) = read_invite(&invite).unwrap();
    assert_eq!(identity.as_ref(), Some(&server.identity));

    let friend = Api::known(&address(server.addr), identity).unwrap();
    let auth = friend.register(&invite, "bob", None, "password1").await;
    assert_eq!(auth.unwrap().user.username, "bob");

    // An owner on the server's own computer isn't encrypted, but the friend
    // who gets the invite is.
    let here = Api::new(&server.addr.to_string()).unwrap();
    assert!(here.base().starts_with("http://"));
    let auth = here.login("ana", "password1").await.unwrap();
    let invite = here.with_token(auth.token).invite_text().await.unwrap();
    assert_eq!(read_invite(&invite).unwrap().1, Some(server.identity));
}

#[tokio::test]
async fn an_unknown_server_gets_nothing() {
    let server = start().await;
    let refused = Refused::Unknown(server.identity.clone());
    let api = Api::new(&address(server.addr)).unwrap();
    let reply = api.register(&server.owner_invite, "ana", None, "password1");
    assert_eq!(reply.await.unwrap_err(), ClientError::Refused(refused));
    assert_eq!(server.users().await, 0);

    let (_gateway, mut updates) = gateway(&api);
    let unknown = GatewayUpdate::Unknown(server.identity.clone());
    assert_eq!(outcome(&mut updates).await, unknown);
    let end = tokio::time::timeout(WAIT, updates.recv()).await;
    assert_eq!(end, Ok(None), "it keeps trying");
}

#[tokio::test]
async fn an_impostor_gets_nothing() {
    let (server, impostor) = (start().await, start().await);
    let known = Some(server.identity.clone());
    let api = Api::known(&address(impostor.addr), known).unwrap();
    let refused = Refused::Changed(impostor.identity.clone());
    // Even with an invite that would work there.
    let reply = api.register(&impostor.owner_invite, "ana", None, "password1");
    assert_eq!(reply.await.unwrap_err(), ClientError::Refused(refused));
    assert_eq!(impostor.users().await, 0);

    // It may pass, so the app goes on trying, and says why.
    let (_gateway, mut updates) = gateway(&api);
    match outcome(&mut updates).await {
        GatewayUpdate::Disconnected { reason, .. } => {
            assert!(reason.contains(&impostor.identity.to_string()), "{reason}");
        }
        other => panic!("{other:?}"),
    }
}

/// A server from before Nerve encrypted.
#[tokio::test]
async fn an_older_server_is_recognized() {
    let db = Db::open_in_memory().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = AppState::new(db);
    tokio::spawn(nerve_server::serve(listener, state, std::future::pending()));
    let api = Api::new(&address(addr)).unwrap();
    let err = api.info().await.unwrap_err();
    assert_eq!(err, ClientError::Refused(Refused::Unencrypted), "{err}");
}

#[tokio::test]
async fn silent_connections_keep_nobody_waiting() {
    let server = start().await;
    let mut silent = Vec::new();
    for n in 0..200 {
        let mut stream = TcpStream::connect(server.addr).await.unwrap();
        if n % 2 == 0 {
            // Half of a greeting.
            stream.write_all(&[0x16, 3, 1]).await.unwrap();
        }
        silent.push(stream);
    }
    let start = Instant::now();
    server.api().info().await.unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
}

/// As at home: the server listens to everyone, and the app gets an address
/// without anything in front. Linux only, for elsewhere the firewall asks.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_address_in_the_network_is_encrypted() {
    // Sends nothing; the system only picks the address it would send from.
    let probe = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    if probe.connect("192.0.2.1:9").is_err() {
        eprintln!("skipped: there is no network here");
        return;
    }
    let here = probe.local_addr().unwrap().ip();
    assert!(!here.is_loopback());

    let server = start_on("0.0.0.0:0").await;
    let at = SocketAddr::new(here, server.addr.port());
    let api = Api::known(&at.to_string(), Some(server.identity.clone())).unwrap();
    assert!(api.base().starts_with("https://"));
    let auth = api
        .register(&server.owner_invite, "ana", None, "password1")
        .await;
    let api = api.with_token(auth.unwrap().token);
    let (_gateway, mut updates) = gateway(&api);
    let connected = outcome(&mut updates).await;
    assert!(
        matches!(connected, GatewayUpdate::Event(_)),
        "{connected:?}"
    );

    // An app from before is told what to do.
    let mut old = TcpStream::connect(at).await.unwrap();
    let request = b"GET /api/info HTTP/1.1\r\nHost: nerve\r\n\r\n";
    old.write_all(request).await.unwrap();
    let mut reply = String::new();
    old.read_to_string(&mut reply).await.unwrap();
    assert!(reply.starts_with("HTTP/1.1 426 "), "{reply}");
    assert!(reply.contains("newer version of Nerve"), "{reply}");
}
