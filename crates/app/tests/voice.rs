//! People talking through a real server with the app's real voice engine.
//! Only the microphones and speakers are simulated.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc as std_mpsc};
use std::time::{Duration, Instant};

use nerve_app::client::{Api, Gateway, GatewayUpdate};
use nerve_app::state::Chat;
use nerve_app::voice::{Call, Switches};
use nerve_proto::{ChannelId, ChannelKind, UserId};
use nerve_server::{AppState, db::Db};
use nerve_voice::devices::{AudioIo, Block, Playback};
use nerve_voice::gate::TalkMode;
use nerve_voice::{FRAME, RATE, Update, VoiceSettings};
use tokio::sync::mpsc;

/// 10 ms from the speakers: when, and how loud each of `TONES` was.
type Played = (Instant, Vec<f32>);

/// A microphone that hears a beeper, and speakers that record.
#[derive(Clone, Default)]
struct FakeDevices {
    beeping: Arc<AtomicBool>,
    tone_hz: f32,
    sent_at: Arc<Mutex<VecDeque<Instant>>>,
    played: Arc<Mutex<Vec<Played>>>,
}

/// How strongly a pure tone is present in a frame (0 to 1).
fn tone(frame: &[f32], hz: f32) -> f32 {
    let step = 2.0 * std::f32::consts::PI * hz / RATE as f32;
    let (mut re, mut im) = (0.0, 0.0);
    for (i, s) in frame.iter().enumerate() {
        re += s * (i as f32 * step).cos();
        im += s * (i as f32 * step).sin();
    }
    2.0 * (re * re + im * im).sqrt() / frame.len() as f32
}

const TONES: [f32; 3] = [500.0, 900.0, 1400.0];

struct Stop(Arc<AtomicBool>);
impl Drop for Stop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl AudioIo for FakeDevices {
    fn start(
        self: Box<Self>,
        blocks: std_mpsc::Sender<Block>,
        playback: Arc<Playback>,
    ) -> Box<dyn Send> {
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = Stop(stopped.clone());
        std::thread::spawn(move || {
            let start = Instant::now();
            let mut was_beeping = false;
            for n in 0u64.. {
                if stopped.load(Ordering::Relaxed) {
                    return;
                }
                let beeping = self.beeping.load(Ordering::Relaxed);
                if beeping && !was_beeping {
                    self.sent_at.lock().unwrap().push_back(Instant::now());
                }
                was_beeping = beeping;
                let samples = (0..FRAME as u64)
                    .map(|i| {
                        // A whisper of noise, so it isn't a "dead" microphone.
                        let hiss = ((n * 480 + i) * 7919 % 3) as f32;
                        let t = (n * FRAME as u64 + i) as f32 / RATE as f32;
                        let sine = (t * self.tone_hz * 2.0 * std::f32::consts::PI).sin();
                        (hiss + if beeping { sine * 12_000.0 } else { 0.0 }) as i16
                    })
                    .collect();
                let _ = blocks.send(Block::Mic {
                    samples,
                    channels: 1,
                    rate: RATE,
                });
                let mut out = [0.0; FRAME];
                playback.fill(&mut out);
                let found = TONES.iter().map(|hz| tone(&out, *hz)).collect();
                self.played.lock().unwrap().push((Instant::now(), found));
                let next = start + Duration::from_millis(10 * (n + 1));
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        });
        Box::new(stop)
    }
}

impl FakeDevices {
    fn new(tone_hz: f32) -> Self {
        Self {
            tone_hz,
            ..Default::default()
        }
    }

    fn beep(&self, on: bool) {
        self.beeping.store(on, Ordering::Relaxed);
    }

    /// The share of the time since `since` in which `hz` was clearly heard.
    fn heard(&self, hz: f32, since: Instant) -> f32 {
        let index = TONES.iter().position(|t| *t == hz).unwrap();
        let played = self.played.lock().unwrap();
        let frames: Vec<_> = played.iter().filter(|(at, _)| *at >= since).collect();
        let loud = frames.iter().filter(|(_, f)| f[index] > 0.1).count();
        loud as f32 / frames.len().max(1) as f32
    }

    /// When `hz` first became audible after `since`.
    fn first_heard(&self, hz: f32, since: Instant) -> Option<Instant> {
        let index = TONES.iter().position(|t| *t == hz).unwrap();
        let played = self.played.lock().unwrap();
        played
            .iter()
            .find(|(at, f)| *at >= since && f[index] > 0.1)
            .map(|(at, _)| *at)
    }
}

/// Plain sound path: the clean-up filters would (rightly) treat tones as noise.
fn plain() -> VoiceSettings {
    VoiceSettings {
        echo_cancellation: false,
        noise_suppression: false,
        auto_gain: false,
        ..Default::default()
    }
}

struct Server {
    addr: SocketAddr,
    owner: Api,
}

async fn start() -> Server {
    start_on("127.0.0.1:0").await
}

/// A server listening on `listen`; the apps reach it at 127.0.0.1.
async fn start_on(listen: &str) -> Server {
    let db = Db::open_in_memory().unwrap();
    let invite = nerve_server::owner_invite_if_needed(&db)
        .await
        .unwrap()
        .unwrap();
    let listener = tokio::net::TcpListener::bind(listen).await.unwrap();
    let addr = SocketAddr::from(([127, 0, 0, 1], listener.local_addr().unwrap().port()));
    let forever = std::future::pending::<()>();
    tokio::spawn(nerve_server::serve(listener, AppState::new(db), forever));
    let api = Api::new(&addr.to_string()).unwrap();
    let auth = api.register(&invite, "ana", None, "password1").await;
    let owner = api.with_token(auth.unwrap().token);
    Server { addr, owner }
}

impl Server {
    async fn member(&self, name: &str) -> Api {
        let invite = self.owner.create_invite().await.unwrap();
        let api = Api::new(&self.addr.to_string()).unwrap();
        let auth = api.register(&invite.code, name, None, "password1").await;
        api.with_token(auth.unwrap().token)
    }
}

/// One person's app, minus the window.
struct Person {
    api: Api,
    gateway: Gateway,
    events: mpsc::UnboundedReceiver<GatewayUpdate>,
    chat: Chat,
    devices: FakeDevices,
    call: Option<(Call, mpsc::UnboundedReceiver<Update>)>,
}

impl Person {
    async fn new(api: Api, tone_hz: f32) -> Self {
        let (gateway, events) = Gateway::spawn(
            &tokio::runtime::Handle::current(),
            api.gateway_url(),
            api.token().unwrap().to_owned(),
        );
        let mut person = Self {
            api,
            gateway,
            events,
            chat: Chat::default(),
            devices: FakeDevices::new(tone_hz),
            call: None,
        };
        while person.chat.me.is_none() {
            person.step().await;
        }
        person
    }

    fn id(&self) -> UserId {
        self.chat.me_id().unwrap()
    }

    fn voice_channel(&self) -> ChannelId {
        let mut channels = self.chat.channels().iter();
        channels.find(|c| c.kind == ChannelKind::Voice).unwrap().id
    }

    fn join(&mut self, settings: VoiceSettings) {
        let call = Call::join(
            &tokio::runtime::Handle::current(),
            &self.api,
            &self.gateway,
            &self.chat,
            self.voice_channel(),
            Switches::default(),
            settings,
            Box::new(self.devices.clone()),
        );
        self.call = Some(call.unwrap());
    }

    /// Handle one gateway or engine update, as the UI does.
    async fn step(&mut self) {
        let engine = async {
            match &mut self.call {
                Some((_, updates)) => updates.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            event = self.events.recv() => {
                if let Some(GatewayUpdate::Event(event)) = event {
                    self.chat.apply((*event).clone());
                    if let Some((call, _)) = &self.call {
                        call.event(&event, &self.chat).expect("still in the call");
                    }
                }
            }
            update = engine => {
                let (call, _) = self.call.as_mut().unwrap();
                let hint = call.update(update.unwrap(), &self.gateway).expect("works");
                assert_eq!(hint, None);
            }
        }
    }

    fn connected(&self) -> bool {
        self.call.as_ref().is_some_and(|(call, _)| call.connected)
    }

    fn sees_speaking(&self, user: UserId) -> bool {
        let people = self.chat.in_voice(self.voice_channel());
        people.iter().any(|p| p.user.id == user && p.speaking)
    }
}

/// Let everyone's app run for a while.
async fn run(people: &mut [&mut Person], time: Duration) {
    let each = people.iter_mut().map(|p| async {
        let _ = tokio::time::timeout(time, async {
            loop {
                p.step().await;
            }
        })
        .await;
    });
    futures_util::future::join_all(each).await;
}

async fn run_until(people: &mut [&mut Person], what: &str, done: impl Fn(&[&mut Person]) -> bool) {
    let start = Instant::now();
    while !done(people) {
        assert!(start.elapsed() < Duration::from_secs(10), "never: {what}");
        run(people, Duration::from_millis(20)).await;
    }
}

const MS: fn(u64) -> Duration = Duration::from_millis;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn three_people_hear_each_other() {
    let server = start().await;
    let mut ana = Person::new(server.owner.clone(), TONES[0]).await;
    let mut bob = Person::new(server.member("bob").await, TONES[1]).await;
    let mut cat = Person::new(server.member("cat").await, TONES[2]).await;

    let started = Instant::now();
    ana.join(plain());
    bob.join(plain());
    let all = |people: &[&mut Person]| people.iter().all(|p| p.connected());
    run_until(&mut [&mut ana, &mut bob], "two connected", all).await;
    println!("connected after {:?}", started.elapsed());
    run(&mut [&mut ana, &mut bob], MS(300)).await;

    // Ana talks: Bob hears her tone (and sees her light up), she doesn't
    // hear herself.
    let from = Instant::now();
    ana.devices.beep(true);
    let ana_id = ana.id();
    run(&mut [&mut ana, &mut bob], MS(1500)).await;
    assert!(bob.sees_speaking(ana_id) && ana.sees_speaking(ana_id));
    let share = bob.devices.heard(TONES[0], from + MS(400));
    assert!(share > 0.97, "gaps: heard only {share}");
    assert_eq!(ana.devices.heard(TONES[0], from), 0.0);
    ana.devices.beep(false);
    run(&mut [&mut ana, &mut bob], MS(700)).await;
    assert!(!bob.sees_speaking(ana_id));

    // Cat joins the running call; then everyone talks at once.
    cat.join(plain());
    run_until(&mut [&mut ana, &mut bob, &mut cat], "cat connected", all).await;
    run(&mut [&mut ana, &mut bob, &mut cat], MS(300)).await;
    let from = Instant::now() + MS(500);
    for p in [&ana, &bob, &cat] {
        p.devices.beep(true);
    }
    run(&mut [&mut ana, &mut bob, &mut cat], MS(1500)).await;
    for (listener, own) in [(&ana, 0), (&bob, 1), (&cat, 2)] {
        for (n, hz) in TONES.iter().enumerate() {
            let share = listener.devices.heard(*hz, from);
            if n == own {
                assert_eq!(share, 0.0, "person {own} hears themselves");
            } else {
                assert!(share > 0.97, "person {own} hears {n} only {share}");
            }
        }
    }

    // Bob leaves; Ana's section for him is reused when he comes back.
    let (call, _) = bob.call.take().unwrap();
    call.leave(&bob.gateway);
    run(&mut [&mut ana, &mut bob, &mut cat], MS(500)).await;
    let from = Instant::now();
    run(&mut [&mut ana, &mut bob, &mut cat], MS(300)).await;
    assert_eq!(ana.devices.heard(TONES[1], from), 0.0);
    assert_eq!(bob.devices.heard(TONES[0], from), 0.0);
    bob.join(plain());
    run_until(&mut [&mut ana, &mut bob, &mut cat], "bob is back", all).await;
    run(&mut [&mut ana, &mut bob, &mut cat], MS(800)).await;
    let from = Instant::now();
    run(&mut [&mut ana, &mut bob, &mut cat], MS(1000)).await;
    assert!(ana.devices.heard(TONES[1], from) > 0.97);
    assert!(cat.devices.heard(TONES[1], from) > 0.97);
}

/// At home the server listens on every address and the owner's app may run on
/// the same computer, at 127.0.0.1. WebRTC sends from the computer's network
/// address even then, and accepts only replies from the address it sent to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_listening_on_every_address_answers_from_the_right_one() {
    let server = start_on("0.0.0.0:0").await;
    let mut ana = Person::new(server.owner.clone(), TONES[0]).await;
    let mut bob = Person::new(server.member("bob").await, TONES[1]).await;
    ana.join(plain());
    bob.join(plain());
    let all = |people: &[&mut Person]| people.iter().all(|p| p.connected());
    run_until(&mut [&mut ana, &mut bob], "two connected", all).await;
    run(&mut [&mut ana, &mut bob], MS(300)).await;
    let from = Instant::now() + MS(400);
    ana.devices.beep(true);
    run(&mut [&mut ana, &mut bob], MS(1200)).await;
    let share = bob.devices.heard(TONES[0], from);
    assert!(share > 0.97, "gaps: heard only {share}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mute_deafen_push_to_talk_and_volume() {
    let server = start().await;
    let mut ana = Person::new(server.owner.clone(), TONES[0]).await;
    let mut bob = Person::new(server.member("bob").await, TONES[1]).await;
    ana.join(plain());
    bob.join(plain());
    let all = |people: &[&mut Person]| people.iter().all(|p| p.connected());
    run_until(&mut [&mut ana, &mut bob], "connected", all).await;
    ana.devices.beep(true);
    run(&mut [&mut ana, &mut bob], MS(800)).await;

    // What Bob hears of Ana, after giving a change time to arrive.
    macro_rules! bob_hears {
        () => {{
            run(&mut [&mut ana, &mut bob], MS(500)).await;
            let from = Instant::now();
            run(&mut [&mut ana, &mut bob], MS(400)).await;
            bob.devices.heard(TONES[0], from)
        }};
    }
    let switch = |p: &Person, muted, deafened| {
        let (call, _) = p.call.as_ref().unwrap();
        call.set_switches(Switches { muted, deafened }, &p.gateway);
    };
    assert!(bob_hears!() > 0.97);
    switch(&ana, true, false);
    assert_eq!(bob_hears!(), 0.0, "muted");
    let seen = bob.chat.in_voice(bob.voice_channel());
    assert!(seen.iter().any(|p| p.user.id == ana.id() && p.state.muted));
    switch(&ana, false, true);
    assert_eq!(bob_hears!(), 0.0, "deafened people don't send either");
    switch(&ana, false, false);
    assert!(bob_hears!() > 0.97);
    switch(&bob, false, true);
    assert_eq!(bob_hears!(), 0.0, "bob is deafened");
    switch(&bob, false, false);

    // Push-to-talk: only while the key is held.
    let call = |p: &Person, f: &dyn Fn(&Call)| f(&p.call.as_ref().unwrap().0);
    let ptt = VoiceSettings {
        mode: TalkMode::PushToTalk,
        // Leave the real keyboard (and macOS's permission question) alone.
        key: String::new(),
        ..plain()
    };
    call(&ana, &|c| c.set_settings(ptt.clone()));
    assert_eq!(bob_hears!(), 0.0, "key not held");
    call(&ana, &|c| c.set_key_held(true));
    assert!(bob_hears!() > 0.97);
    call(&ana, &|c| c.set_key_held(false));
    assert_eq!(bob_hears!(), 0.0);
    call(&ana, &|c| c.set_key_held(true));

    // Bob turns Ana down to nothing, just for himself.
    let mut quiet = plain();
    quiet.volumes.insert(ana.id(), 0.0);
    call(&bob, &|c| c.set_settings(quiet.clone()));
    assert_eq!(bob_hears!(), 0.0);
    call(&bob, &|c| c.set_settings(plain()));
    assert!(bob_hears!() > 0.97);
}

/// Mouth to ear, without the sound cards' own delay (usually 10–30 ms more).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delay_is_low() {
    let server = start().await;
    let mut ana = Person::new(server.owner.clone(), TONES[0]).await;
    let mut bob = Person::new(server.member("bob").await, TONES[1]).await;
    ana.join(plain());
    bob.join(plain());
    let all = |people: &[&mut Person]| people.iter().all(|p| p.connected());
    run_until(&mut [&mut ana, &mut bob], "connected", all).await;
    run(&mut [&mut ana, &mut bob], MS(2000)).await;

    let mut delays = Vec::new();
    for _ in 0..10 {
        ana.devices.beep(true);
        run(&mut [&mut ana, &mut bob], MS(400)).await;
        ana.devices.beep(false);
        run(&mut [&mut ana, &mut bob], MS(600)).await;
        let sent = ana.devices.sent_at.lock().unwrap().pop_front().unwrap();
        let heard = bob.devices.first_heard(TONES[0], sent).expect("beep heard");
        delays.push((heard - sent).as_millis());
    }
    delays.sort_unstable();
    println!("delay, 10 beeps: {delays:?} ms");
    assert!(delays[5] < 150, "median {} ms", delays[5]);
}

/// Quitting the app during a call used to crash inside libwebrtc.
#[test]
fn quitting_mid_call_is_clean() {
    for _ in 0..5 {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let people = runtime.block_on(async {
            let server = start().await;
            let mut ana = Person::new(server.owner.clone(), TONES[0]).await;
            let mut bob = Person::new(server.member("bob").await, TONES[1]).await;
            ana.join(plain());
            bob.join(plain());
            let all = |people: &[&mut Person]| people.iter().all(|p| p.connected());
            run_until(&mut [&mut ana, &mut bob], "connected", all).await;
            (ana, bob)
        });
        drop(runtime);
        drop(people);
    }
}
