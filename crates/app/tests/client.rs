//! The app's networking and chat state against a real Nerve server running
//! in this process.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nerve_app::avatar;
use nerve_app::client::{Api, Copy, Gateway, GatewayUpdate, Page};
use nerve_app::outgoing::{Delivered, Outgoing};
use nerve_app::pictures::{self, Prepared};
use nerve_app::state::Chat;
use nerve_proto::{ChannelKind, ClientEvent, ServerEvent};
use nerve_server::{AppState, db::Db};
use tokio::sync::{mpsc, oneshot};

const WAIT: Duration = Duration::from_secs(5);

struct Server {
    addr: SocketAddr,
    owner_invite: Option<String>,
    _stop: oneshot::Sender<()>,
}

async fn start_on(addr: &str, db_path: Option<&Path>) -> Server {
    let db = match db_path {
        Some(path) => Db::open(path).unwrap(),
        None => Db::open_in_memory().unwrap(),
    };
    let owner_invite = nerve_server::owner_invite_if_needed(&db).await.unwrap();
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    tokio::spawn(nerve_server::serve(listener, AppState::new(db), async {
        let _ = stopped.await;
    }));
    Server {
        addr,
        owner_invite,
        _stop: stop,
    }
}

async fn start() -> Server {
    start_on("127.0.0.1:0", None).await
}

impl Server {
    fn api(&self) -> Api {
        Api::new(&self.addr.to_string()).unwrap()
    }

    async fn owner(&self) -> Api {
        let auth = self
            .api()
            .register(
                self.owner_invite.as_deref().unwrap(),
                "ana",
                Some("Ana"),
                "password1",
            )
            .await
            .unwrap();
        self.api().with_token(auth.token)
    }
}

async fn member(server: &Server, owner: &Api, name: &str) -> Api {
    let invite = owner.create_invite().await.unwrap();
    let auth = server
        .api()
        .register(&invite.code, name, None, "password1")
        .await
        .unwrap();
    server.api().with_token(auth.token)
}

fn gateway(api: &Api) -> (Gateway, mpsc::UnboundedReceiver<GatewayUpdate>) {
    Gateway::spawn(
        &tokio::runtime::Handle::current(),
        api.gateway_url(),
        api.token().unwrap().to_owned(),
    )
}

/// Next server event, skipping connection status updates.
async fn next_event(updates: &mut mpsc::UnboundedReceiver<GatewayUpdate>) -> ServerEvent {
    loop {
        match tokio::time::timeout(WAIT, updates.recv()).await {
            Ok(Some(GatewayUpdate::Event(event))) => return *event,
            Ok(Some(GatewayUpdate::Connecting { .. })) => continue,
            other => panic!("expected an event, got {other:?}"),
        }
    }
}

/// Apply events to `chat` until one matches `want`; returns that one.
async fn until(
    updates: &mut mpsc::UnboundedReceiver<GatewayUpdate>,
    chat: &mut Chat,
    want: impl Fn(&ServerEvent) -> bool,
) -> ServerEvent {
    loop {
        let event = next_event(updates).await;
        chat.apply(event.clone());
        if want(&event) {
            return event;
        }
    }
}

/// Apply events until the chat is as wanted.
async fn wait_until(
    updates: &mut mpsc::UnboundedReceiver<GatewayUpdate>,
    chat: &mut Chat,
    wanted: impl Fn(&Chat) -> bool,
) {
    while !wanted(chat) {
        chat.apply(next_event(updates).await);
    }
}

async fn next_update(updates: &mut mpsc::UnboundedReceiver<GatewayUpdate>) -> GatewayUpdate {
    tokio::time::timeout(WAIT, updates.recv())
        .await
        .expect("an update in time")
        .expect("gateway still running")
}

#[tokio::test]
async fn sign_up_and_sign_in_errors_are_readable() {
    let server = start().await;
    let owner = server.owner().await;
    let me = owner.me().await.unwrap();
    assert_eq!(
        (me.username.as_str(), me.display_name.as_str()),
        ("ana", "Ana")
    );

    let wrong = server.api().login("Ana ", "nope-nope").await.unwrap_err();
    assert_eq!(wrong.code(), Some("invalid_credentials"));
    assert!(!wrong.to_string().is_empty());

    let ok = server.api().login("  ANA", "password1").await;
    assert!(ok.is_ok(), "usernames are trimmed and lowercased");

    let bad_invite = server
        .api()
        .register("zzzzzzzzzz", "bob", None, "password1")
        .await
        .unwrap_err();
    assert!(bad_invite.code().is_some(), "{bad_invite:?}");

    let unreachable = Api::new("127.0.0.1:1").unwrap().info().await.unwrap_err();
    assert!(
        unreachable
            .to_string()
            .starts_with("can't reach the server"),
        "{unreachable}"
    );
}

#[tokio::test]
async fn live_chat_between_two_people() {
    let server = start().await;
    let ana = server.owner().await;
    let (_ana_gw, mut ana_events) = gateway(&ana);
    let mut ana_chat = Chat::default();
    ana_chat.apply(next_event(&mut ana_events).await);
    let general = ana_chat.first_text_channel().expect("a text channel");

    // Bob joins with an invite and comes online.
    let bob = member(&server, &ana, "bob").await;
    until(
        &mut ana_events,
        &mut ana_chat,
        |e| matches!(e, ServerEvent::UserJoined { user } if user.username == "bob"),
    )
    .await;
    let (bob_gw, mut bob_events) = gateway(&bob);
    let mut bob_chat = Chat::default();
    bob_chat.apply(next_event(&mut bob_events).await);
    let bob_id = bob_chat.me_id().unwrap();
    until(
        &mut ana_events,
        &mut ana_chat,
        |e| matches!(e, ServerEvent::Presence { user_id, online: true } if *user_id == bob_id),
    )
    .await;
    assert_eq!(ana_chat.members().0.len(), 2, "both online");

    // Ana opens #general, then Bob types and sends.
    let page = ana.messages(general, Page::Latest).await.unwrap();
    ana_chat.latest_loaded(general, page, 50);
    bob_gw.send(ClientEvent::Typing {
        channel_id: general,
    });
    until(&mut ana_events, &mut ana_chat, |e| {
        matches!(e, ServerEvent::Typing { .. })
    })
    .await;
    let typers = ana_chat.typing_in(general, std::time::Instant::now());
    assert_eq!(
        typers
            .iter()
            .map(|u| u.username.as_str())
            .collect::<Vec<_>>(),
        ["bob"]
    );

    bob_chat.latest_loaded(general, vec![], 50);
    bob_chat.add_pending(general, "n-1".into(), "hello ana".into());
    let sent = bob.send_message(general, "hello ana", "n-1").await;
    bob_chat.send_finished(general, "n-1", sent.map_err(|e| e.to_string()));
    until(&mut bob_events, &mut bob_chat, |e| {
        matches!(e, ServerEvent::MessageCreated { .. })
    })
    .await;
    let log = bob_chat.log(general).unwrap();
    assert!(log.pending.is_empty());
    assert_eq!(log.messages.len(), 1, "own message shows exactly once");

    until(&mut ana_events, &mut ana_chat, |e| {
        matches!(e, ServerEvent::MessageCreated { .. })
    })
    .await;
    let log = ana_chat.log(general).unwrap();
    assert_eq!(log.messages.last().unwrap().content, "hello ana");
    assert!(
        ana_chat
            .typing_in(general, std::time::Instant::now())
            .is_empty(),
        "sending clears typing"
    );

    // Bob deletes it; Ana sees it go. Then Bob quits the app.
    let id = log.messages.last().unwrap().id;
    bob.delete_message(id).await.unwrap();
    until(&mut ana_events, &mut ana_chat, |e| {
        matches!(e, ServerEvent::MessageDeleted { .. })
    })
    .await;
    assert!(ana_chat.log(general).unwrap().messages.is_empty());

    drop(bob_gw);
    until(
        &mut ana_events,
        &mut ana_chat,
        |e| matches!(e, ServerEvent::Presence { user_id, online: false } if *user_id == bob_id),
    )
    .await;
    assert!(!ana_chat.is_online(bob_id));
}

#[tokio::test]
async fn history_pages_back_to_the_start() {
    let server = start().await;
    let ana = server.owner().await;
    let mut chat = Chat::default();
    let (_gw, mut events) = gateway(&ana);
    chat.apply(next_event(&mut events).await);
    let general = chat.first_text_channel().unwrap();
    for n in 0..120 {
        ana.send_message(general, &format!("m{n}"), &format!("n{n}"))
            .await
            .unwrap();
    }

    let latest = ana.messages(general, Page::Latest).await.unwrap();
    chat.latest_loaded(general, latest, 50);
    while chat.log(general).unwrap().has_older {
        let oldest = chat.oldest_loaded(general).unwrap();
        let page = ana.messages(general, Page::Before(oldest)).await.unwrap();
        chat.older_loaded(general, page, 50);
    }
    let log = chat.log(general).unwrap();
    assert_eq!(log.messages.len(), 120);
    assert_eq!(log.messages.first().unwrap().content, "m0");
    assert_eq!(log.messages.last().unwrap().content, "m119");
}

#[tokio::test]
async fn a_friends_new_picture_arrives_at_once() {
    let server = start().await;
    let ana = server.owner().await;
    let ben = member(&server, &ana, "ben").await;
    let (_gateway, mut updates) = gateway(&ana);
    let ready = next_event(&mut updates).await;
    let mut chat = Chat::default();
    chat.apply(ready);

    // Like a photo: soft shapes with some noise, 12 megapixels.
    let photo = image::RgbImage::from_fn(4000, 3000, |x, y| {
        let wave = |a: u32, b: f32| ((a as f32 / b).sin() * 90.) as i32 + 128;
        let noise = ((x * 7919) ^ (y * 104_729)) % 13;
        image::Rgb([wave(x, 310.), wave(y, 270.), wave(x + y, 500.)].map(|c| c as u8 + noise as u8))
    });
    let file = tempfile::NamedTempFile::with_suffix(".jpg").unwrap();
    photo.save(file.path()).unwrap();

    let start = std::time::Instant::now();
    let packed = avatar::from_file(file.path()).unwrap();
    let shrunk = start.elapsed();
    let size = packed.len();
    let start = std::time::Instant::now();
    let changed = ben.set_avatar(Some(packed.clone())).await.unwrap();
    until(&mut updates, &mut chat, |e| {
        matches!(e, ServerEvent::UserUpdated { .. })
    })
    .await;
    let name = chat.user(changed.id).unwrap().avatar.clone().unwrap();
    let received = ana.avatar(changed.id, &name).await.unwrap();
    println!(
        "12 megapixels become {} KB in {shrunk:?}; a friend has them after {:?}",
        size / 1024,
        start.elapsed()
    );
    assert_eq!(received, packed);
    avatar::unpack(&received).unwrap();
    assert!(size < 100 * 1024, "{size} bytes");

    let changed = ben.set_avatar(None).await.unwrap();
    assert_eq!(changed.avatar, None);
    let problem = ana.avatar(changed.id, &name).await.unwrap_err();
    assert_eq!(problem.to_string(), "no such picture");
    let problem = ben.set_avatar(Some(b"nonsense".to_vec())).await;
    assert!(problem.unwrap_err().to_string().contains("256"));
}

#[tokio::test]
async fn bad_session_stops_the_gateway() {
    let server = start().await;
    let (_gw, mut updates) = Gateway::spawn(
        &tokio::runtime::Handle::current(),
        server.api().gateway_url(),
        "not-a-real-token".into(),
    );
    assert!(matches!(
        next_update(&mut updates).await,
        GatewayUpdate::Connecting { attempt: 1 }
    ));
    assert_eq!(next_update(&mut updates).await, GatewayUpdate::Unauthorized);
    assert!(
        updates.recv().await.is_none(),
        "gives up instead of retrying"
    );
}

/// A TCP relay we can cut, like a Wi-Fi drop between app and server.
struct Relay {
    accept: tokio::task::JoinHandle<()>,
    links: std::sync::Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>,
}

impl Relay {
    async fn start(listen: &str, target: SocketAddr) -> (Relay, SocketAddr) {
        let listener = tokio::net::TcpListener::bind(listen).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let links: std::sync::Arc<std::sync::Mutex<Vec<_>>> = Default::default();
        let tracked = links.clone();
        let accept = tokio::spawn(async move {
            while let Ok((mut inbound, _)) = listener.accept().await {
                let link = tokio::spawn(async move {
                    if let Ok(mut outbound) = tokio::net::TcpStream::connect(target).await {
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                    }
                });
                tracked.lock().unwrap().push(link);
            }
        });
        (Relay { accept, links }, addr)
    }

    fn cut(self) {
        self.accept.abort();
        for link in self.links.lock().unwrap().drain(..) {
            link.abort();
        }
    }
}

#[tokio::test]
async fn reconnects_after_the_network_drops() {
    let server = start().await;
    let ana = server.owner().await;
    let (relay, relay_addr) = Relay::start("127.0.0.1:0", server.addr).await;
    let via_relay = Api::new(&relay_addr.to_string())
        .unwrap()
        .with_token(ana.token().unwrap());
    let (_gw, mut updates) = gateway(&via_relay);
    assert!(matches!(
        next_event(&mut updates).await,
        ServerEvent::Ready { .. }
    ));

    relay.cut();
    loop {
        match next_update(&mut updates).await {
            GatewayUpdate::Disconnected { retry_in, .. } => {
                assert_eq!(retry_in, Duration::from_secs(1), "first retry is quick");
                break;
            }
            GatewayUpdate::Event(_) => continue,
            other => panic!("unexpected {other:?}"),
        }
    }
    // The network comes back on the same address.
    let (relay, _) = Relay::start(&relay_addr.to_string(), server.addr).await;
    let ready = loop {
        match next_update(&mut updates).await {
            GatewayUpdate::Event(event) if matches!(*event, ServerEvent::Ready { .. }) => {
                break *event;
            }
            GatewayUpdate::Unauthorized => panic!("session should still be valid"),
            _ => continue,
        }
    };
    assert!(matches!(ready, ServerEvent::Ready { ref user, .. } if user.username == "ana"));
    relay.cut();
}

#[tokio::test]
async fn admins_create_rename_and_delete_channels() {
    let server = start().await;
    let owner = server.owner().await;
    let member = member(&server, &owner, "ben").await;
    let (_gateway, mut updates) = gateway(&member);
    let mut chat = Chat::default();
    wait_until(&mut updates, &mut chat, |c| c.me.is_some()).await;

    let kinds = [
        (ChannelKind::Voice, " Кино и Игры ", "Кино и Игры"),
        (ChannelKind::Text, " Кино и Игры ", "кино-и-игры"),
    ];
    for (kind, typed, name) in kinds {
        let made = owner.create_channel(typed, kind).await.unwrap();
        assert_eq!((made.name.as_str(), made.kind), (name, kind));
        let id = made.id;
        // The others see it at once.
        wait_until(&mut updates, &mut chat, |c| c.channel(id).is_some()).await;

        member.create_channel("mine", kind).await.unwrap_err();
        member.rename_channel(id, "mine").await.unwrap_err();
        member.delete_channel(id).await.unwrap_err();

        let renamed = owner.rename_channel(id, "movies").await.unwrap();
        assert_eq!(renamed.kind, kind);
        let is_renamed = |c: &Chat| c.channel(id).is_some_and(|c| c.name == "movies");
        wait_until(&mut updates, &mut chat, is_renamed).await;
        owner.rename_channel(id, "   ").await.unwrap_err();

        owner.delete_channel(id).await.unwrap();
        wait_until(&mut updates, &mut chat, |c| c.channel(id).is_none()).await;
        owner.delete_channel(id).await.unwrap_err();
    }
}

/// A server that keeps pictures in this folder.
async fn with_pictures(folder: &Path) -> Server {
    let db = Db::open_in_memory().unwrap();
    let owner_invite = nerve_server::owner_invite_if_needed(&db).await.unwrap();
    let pictures = nerve_server::pictures::Pictures::of(folder.into(), 1_000_000_000, 100);
    let state = AppState::new(db).with_pictures(pictures);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    tokio::spawn(nerve_server::serve(listener, state, async {
        let _ = stopped.await;
    }));
    Server {
        addr,
        owner_invite,
        _stop: stop,
    }
}

/// So much noise that it has a few MB, whatever packs it.
fn heavy(width: u32, height: u32) -> Arc<Prepared> {
    let mut seed = 1u32;
    let noise = image::RgbImage::from_fn(width, height, |_, _| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        image::Rgb([seed as u8, (seed >> 8) as u8, (seed >> 16) as u8])
    });
    let mut file = std::io::Cursor::new(Vec::new());
    noise.write_to(&mut file, image::ImageFormat::Bmp).unwrap();
    Arc::new(Prepared::new("шум.bmp", file.into_inner()).unwrap())
}

async fn general(api: &Api) -> i64 {
    let (_gateway, mut updates) = gateway(api);
    let mut chat = Chat::default();
    chat.apply(next_event(&mut updates).await);
    chat.first_text_channel().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn pictures_get_to_the_others() {
    let folder = tempfile::tempdir().unwrap();
    let server = with_pictures(folder.path()).await;
    let ana = server.owner().await;
    let bob = member(&server, &ana, "bob").await;
    let general = general(&ana).await;
    let picture = heavy(1900, 1100);
    let size = picture.content.len();
    println!("{} KB", size / 1024);
    let message = Outgoing::new(
        general,
        String::new(),
        vec![picture.clone(), picture.clone()],
    );
    let start = Instant::now();
    let sent = message.deliver(&ana).await.unwrap();
    println!("sent in {:?}", start.elapsed());
    let Delivered::Now(sent) = sent else {
        panic!("{sent:?}");
    };
    assert_eq!(message.progress.sent(), message.size());

    let seen = bob.messages(general, Page::Latest).await.unwrap();
    assert_eq!(seen, [sent]);
    let there = &seen[0].pictures[1];
    assert_eq!(there.name, "шум.jpg");
    assert_eq!((there.width, there.height), (1900, 1100));
    let start = Instant::now();
    let whole = bob.picture(&there.id, Copy::Whole).await.unwrap();
    println!("fetched in {:?}", start.elapsed());
    assert_eq!(whole, &*picture.content);
    let small = bob.picture(&there.id, Copy::Small).await.unwrap();
    assert_eq!(small, &**picture.small.as_ref().unwrap());
    let shown = pictures::unpack(&small, 440, 255).unwrap();
    assert_eq!(shown.dimensions(), (440, 255));
}

/// The server's folder can't be used at first, as if the connection broke
/// between two pictures.
#[tokio::test(flavor = "multi_thread")]
async fn another_try_goes_on_where_the_last_one_ended() {
    let folder = tempfile::tempdir().unwrap();
    let server = with_pictures(folder.path()).await;
    let ana = server.owner().await;
    let general = general(&ana).await;
    let picture = heavy(300, 200);
    let two = vec![picture.clone(), picture.clone()];
    let message = Outgoing::new(general, "two".into(), two);

    // An address where nobody answers.
    let away = Api::new("127.0.0.1:9").unwrap().with_token("x");
    assert!(message.deliver(&away).await.is_err());
    assert!(
        ana.messages(general, Page::Latest)
            .await
            .unwrap()
            .is_empty()
    );

    // Cut off in the middle: the first one is there, the second isn't.
    message.progress.go_gently(true);
    let enough = picture.size() as u64 * 3 / 2;
    tokio::select! {
        done = message.deliver(&ana) => panic!("too fast: {done:?}"),
        () = async {
            while message.progress.sent() < enough {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        } => {}
    }
    message.progress.go_gently(false);
    let before = message.progress.sent();
    let done = message.deliver(&ana).await.unwrap();
    assert!(matches!(done, Delivered::Now(_)), "{done:?}");
    let again = message.progress.sent() - before;
    assert_eq!(again, picture.size() as u64, "only the second one");

    // The answer got lost: it must not come twice.
    let done = message.deliver(&ana).await.unwrap();
    assert!(matches!(done, Delivered::Before), "{done:?}");
    assert_eq!(ana.messages(general, Page::Latest).await.unwrap().len(), 1);

    // Taken back before it was sent.
    let other = Outgoing::new(9999, String::new(), vec![picture.clone()]);
    let files = || std::fs::read_dir(folder.path()).unwrap().count();
    let before = files();
    assert!(other.deliver(&ana).await.is_err());
    assert!(files() > before);
    other.take_back(&ana).await;
    assert_eq!(files(), before);
}

/// Your viewers need the connection more.
#[tokio::test(flavor = "multi_thread")]
async fn uploads_are_gentle_while_you_share() {
    let folder = tempfile::tempdir().unwrap();
    let server = with_pictures(folder.path()).await;
    let ana = server.owner().await;
    let general = general(&ana).await;
    let picture = heavy(800, 500);
    let mut took = Vec::new();
    for gently in [false, true] {
        let message = Outgoing::new(general, String::new(), vec![picture.clone()]);
        message.progress.go_gently(gently);
        let start = Instant::now();
        message.deliver(&ana).await.unwrap();
        took.push(start.elapsed().as_secs_f64());
    }
    let mbit = |secs: f64| picture.size() as f64 * 8. / 1e6 / secs;
    println!("{:.0} Mbit/s, {:.1} gently", mbit(took[0]), mbit(took[1]));
    assert!(mbit(took[0]) > 20.);
    assert!(mbit(took[1]) < 4.2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_from_before_says_so() {
    let server = start().await;
    let ana = server.owner().await;
    let message = Outgoing::new(1, String::new(), vec![heavy(20, 20)]);
    let problem = message.deliver(&ana).await.unwrap_err().to_string();
    assert_eq!(
        problem,
        "this Nerve server is too old for that and needs an update"
    );
}
