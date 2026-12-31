//! People talking and sharing screens through a real server with the app's
//! real voice engine. Only the microphones, speakers and screens are
//! simulated.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc as std_mpsc};
use std::time::{Duration, Instant};

use nerve_app::client::{Api, Gateway, GatewayUpdate};
use nerve_app::state::Chat;
use nerve_app::voice::{Call, Switches};
use nerve_proto::{ChannelId, ChannelKind, StreamInfo, UserId};
use nerve_server::{AppState, db::Db};
use nerve_voice::devices::{AudioIo, Block, Playback};
use nerve_voice::encoder::{Encode, Encoded, Encoders, Event, Fill, Format, OnEvent};
use nerve_voice::gate::TalkMode;
use nerve_voice::stream::{
    FrameSink, Picture, Pictures, Quality, ScreenSource, Share, SoundSink, SoundSource, Wanted,
};
use nerve_voice::{FRAME, NoiseSuppression, RATE, Update, VoiceSettings};
use tokio::sync::mpsc;

/// The screen tests take the computer to themselves (in real life every app
/// has its own); the voice tests share it.
static MACHINE: std::sync::LazyLock<tokio::sync::RwLock<()>> =
    std::sync::LazyLock::new(tokio::sync::RwLock::default);

/// 10 ms from the speakers: when, and how loud each of `TONES` was (both
/// sides together, then left and right alone).
type Played = (Instant, Vec<f32>, [Vec<f32>; 2]);

const LEFT: usize = 0;
const RIGHT: usize = 1;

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
                let mut stereo = [0.0; FRAME * 2];
                playback.fill_stereo(&mut stereo);
                let side =
                    |n: usize| -> Vec<f32> { stereo.iter().skip(n).step_by(2).copied().collect() };
                let (left, right) = (side(LEFT), side(RIGHT));
                let both: Vec<f32> = left
                    .iter()
                    .zip(&right)
                    .map(|(l, r)| (l + r) / 2.0)
                    .collect();
                let tones = |out: &[f32]| TONES.iter().map(|hz| tone(out, *hz)).collect();
                let found = (Instant::now(), tones(&both), [tones(&left), tones(&right)]);
                self.played.lock().unwrap().push(found);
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
        let frames: Vec<_> = played.iter().filter(|(at, ..)| *at >= since).collect();
        let loud = frames.iter().filter(|(_, f, _)| f[index] > 0.1).count();
        loud as f32 / frames.len().max(1) as f32
    }

    /// The same, for one side only.
    fn heard_on(&self, side: usize, hz: f32, since: Instant) -> f32 {
        let index = TONES.iter().position(|t| *t == hz).unwrap();
        let played = self.played.lock().unwrap();
        let frames: Vec<_> = played.iter().filter(|(at, ..)| *at >= since).collect();
        let loud = frames.iter().filter(|(.., s)| s[side][index] > 0.1).count();
        loud as f32 / frames.len().max(1) as f32
    }

    /// When `hz` first became audible after `since`.
    fn first_heard(&self, hz: f32, since: Instant) -> Option<Instant> {
        let index = TONES.iter().position(|t| *t == hz).unwrap();
        let played = self.played.lock().unwrap();
        played
            .iter()
            .find(|(at, f, _)| *at >= since && f[index] > 0.1)
            .map(|(at, ..)| *at)
    }
}

/// Plain sound path: the clean-up filters would (rightly) treat tones as noise.
fn plain() -> VoiceSettings {
    VoiceSettings {
        echo_cancellation: false,
        noise_suppression: NoiseSuppression::Off,
        auto_gain: false,
        ..Default::default()
    }
}

struct Server {
    addr: SocketAddr,
    owner: Api,
}

async fn start() -> Server {
    // See `Connection::accept`.
    let listen = if cfg!(windows) {
        "0.0.0.0:0"
    } else {
        "127.0.0.1:0"
    };
    start_on(listen).await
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
    /// What the app would show as a problem. Only a test that expects one
    /// may have it.
    told: Vec<String>,
    expects_problem: bool,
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
            told: Vec::new(),
            expects_problem: false,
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
                    if let Some((call, _)) = &mut self.call {
                        call.event(&event, &self.chat).expect("still in the call");
                    }
                }
            }
            update = engine => {
                let (call, _) = self.call.as_mut().unwrap();
                let hint = call.update(update.unwrap(), &self.gateway).expect("works");
                assert!(hint.is_none() || self.expects_problem, "{hint:?}");
                self.told.extend(hint);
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

    fn sees_stream(&self, user: UserId) -> bool {
        let people = self.chat.in_voice(self.voice_channel());
        people
            .iter()
            .any(|p| p.user.id == user && p.state.stream.is_some())
    }

    /// Share a moving test pattern, with stereo test tones if `sound`.
    fn share(&mut self, sound: bool) {
        // Drawn first, so that takes no time away from the stream.
        std::sync::LazyLock::force(&LANDSCAPE);
        self.share_this(Share {
            screen: Box::new(FakeScreen),
            sound: sound.then(|| Box::new(FakeSound) as Box<dyn SoundSource>),
            quality: QUALITY,
            encoders: None,
        });
    }

    fn share_this(&mut self, share: Share) {
        let (call, _) = self.call.as_mut().unwrap();
        let sound = share.sound.is_some();
        let title = "Test pattern".into();
        call.share(Some((share, StreamInfo { title, sound })), &self.gateway);
    }

    fn stop_sharing(&mut self) {
        let (call, _) = self.call.as_mut().unwrap();
        call.share(None, &self.gateway);
    }

    /// Watch someone's screen; returns a log of the pictures that arrive.
    fn watch(&mut self, user: UserId) -> Seen {
        let (call, _) = self.call.as_mut().unwrap();
        call.watch(Some(user));
        Seen::follow(call.pictures())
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
    let _machine = MACHINE.read().await;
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
    let _machine = MACHINE.read().await;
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
    let _machine = MACHINE.read().await;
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
    let _machine = MACHINE.read().await;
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
    let _machine = MACHINE.blocking_read();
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

// ---------------------------------------------------------------------------
// Screen sharing

/// The fake screen's size, and how well it's shared.
const SCREEN: (u32, u32) = (1280, 720);
const QUALITY: Quality = Quality::HD_30;

/// The pictures per second a viewer must get. Three people's whole apps and
/// the server share one computer here: 10 cores give all 30 (hardware or
/// software encoder), while GitHub's 2-core Linux machine gave 19 and 14.5
/// (PR #15). There this test checks that the stream works, not its speed.
fn expected_fps() -> f32 {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    if cores >= 4 {
        QUALITY.fps as f32 * 0.8
    } else {
        10.0
    }
}

/// A landscape with fine detail moving sideways, like a game: real work for
/// the encoder (one set up for documents sends 4 pictures a second of this),
/// cheap to make (each picture is a window into the landscape).
struct FakeScreen;

/// Two screens wide, the second like the first, so it can go round.
static LANDSCAPE: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| {
    let (w, h) = (SCREEN.0 as usize, SCREEN.1 as usize);
    let mut world = Vec::with_capacity(w * 2 * h * 4);
    for y in 0..h {
        let row = world.len();
        for x in 0..w {
            let land = hills(x, y, 120) / 2 + hills(x, y, 27) / 3;
            let grass = hills(x, y, 4) / 6;
            world.extend([land + grass, land / 8 * 7 + grass, land / 2, 255]);
        }
        world.extend_from_within(row..);
    }
    world
});

/// Smooth, seemingly random brightness that changes over `size` pixels.
fn hills(x: usize, y: usize, size: usize) -> u8 {
    let corner = |x: usize, y: usize| {
        let h = (x as u32).wrapping_mul(0x9E37_79B1) ^ (y as u32).wrapping_mul(0x85EB_CA77);
        ((h ^ (h >> 15)).wrapping_mul(0x2C1B_3C6D) >> 24) as usize
    };
    let (cx, cy, fx, fy) = (x / size, y / size, x % size, y % size);
    let mix = |a: usize, b: usize, f: usize| (a * (size - f) + b * f) / size;
    let top = mix(corner(cx, cy), corner(cx + 1, cy), fx);
    let bottom = mix(corner(cx, cy + 1), corner(cx + 1, cy + 1), fx);
    mix(top, bottom, fy) as u8
}

impl ScreenSource for FakeScreen {
    fn start(self: Box<Self>, sink: FrameSink) -> anyhow::Result<Box<dyn Send>> {
        let (w, h) = (SCREEN.0 as usize, SCREEN.1 as usize);
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = Stop(stopped.clone());
        std::thread::spawn(move || {
            let mut picture = vec![0u8; w * h * 4];
            let start = Instant::now();
            for n in 0u32.. {
                if stopped.load(Ordering::Relaxed) {
                    return;
                }
                let shift = (n as usize * 24) % w;
                for (row, out) in picture.chunks_exact_mut(w * 4).enumerate() {
                    let from = (row * w * 2 + shift) * 4;
                    out.copy_from_slice(&LANDSCAPE[from..from + w * 4]);
                }
                sink.push_bgra(&picture, SCREEN.0 * 4, SCREEN.0, SCREEN.1);
                let next = start + Duration::from_secs(n as u64 + 1) / QUALITY.fps;
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        });
        Ok(Box::new(stop))
    }
}

/// `TONES[0]` on the left, `TONES[2]` on the right.
struct FakeSound;

impl SoundSource for FakeSound {
    fn start(self: Box<Self>, sink: SoundSink) -> anyhow::Result<Box<dyn Send>> {
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = Stop(stopped.clone());
        std::thread::spawn(move || {
            let start = Instant::now();
            for n in 0u64.. {
                if stopped.load(Ordering::Relaxed) {
                    return;
                }
                let mut frame = Vec::with_capacity(FRAME * 2);
                for i in 0..FRAME as u64 {
                    let t = (n * FRAME as u64 + i) as f32 / RATE as f32;
                    for hz in [TONES[0], TONES[2]] {
                        let sine = (t * hz * 2.0 * std::f32::consts::PI).sin();
                        frame.push((sine * 12_000.0) as i16);
                    }
                }
                sink.push(&frame);
                let next = start + Duration::from_millis(10 * (n + 1));
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        });
        Ok(Box::new(stop))
    }
}

/// A picture that reached a viewer: when, its size, and its delay (µs).
type Shown = (Instant, (u32, u32), Option<u64>);

/// Every picture that reached a viewer, and the last one itself.
#[derive(Clone, Default)]
struct Seen(Arc<Mutex<Vec<Shown>>>, Arc<Mutex<Option<Arc<Picture>>>>);

impl Seen {
    fn follow(mut pictures: Pictures) -> Seen {
        let seen = Seen::default();
        let log = seen.clone();
        tokio::spawn(async move {
            while pictures.changed().await.is_ok() {
                let picture = pictures.borrow_and_update().clone();
                if let Some(p) = picture {
                    let entry = (Instant::now(), (p.width, p.height), p.delay_us);
                    log.0.lock().unwrap().push(entry);
                    *log.1.lock().unwrap() = Some(p);
                }
            }
        });
        seen
    }

    /// How much of the landscape's fine detail the last picture still has,
    /// from 0 (a blur) to about 1.
    fn detail(&self) -> f64 {
        fn roughness(bgra: &[u8]) -> f64 {
            let greens = bgra.chunks_exact(4).map(|px| px[1] as i32);
            let steps = greens.clone().zip(greens.skip(1));
            let total: i64 = steps.map(|(a, b)| (a - b).abs() as i64).sum();
            total as f64 / bgra.len() as f64
        }
        let last = self.1.lock().unwrap().take().expect("a picture");
        roughness(&last.take()) / roughness(&LANDSCAPE)
    }

    fn count(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    fn first(&self) -> Option<Instant> {
        self.0.lock().unwrap().first().map(|p| p.0)
    }

    /// Pictures per second since `since`.
    fn fps(&self, since: Instant) -> f32 {
        let seen = self.0.lock().unwrap();
        let n = seen.iter().filter(|p| p.0 >= since).count();
        n as f32 / since.elapsed().as_secs_f32()
    }

    /// The fewest pictures in any half second of the first 3 s.
    fn fewest_at_the_start(&self) -> usize {
        let seen = self.0.lock().unwrap();
        let times: Vec<_> = seen.iter().map(|p| (p.0 - seen[0].0).as_millis()).collect();
        let half = |n| times.iter().filter(|t| **t / 500 == n).count();
        (0..6).map(half).min().unwrap()
    }

    fn sizes(&self) -> Vec<(u32, u32)> {
        let mut sizes: Vec<_> = self.0.lock().unwrap().iter().map(|p| p.1).collect();
        sizes.dedup();
        sizes
    }

    /// Capture → shown delays in ms: (median, 95th percentile).
    fn delays_ms(&self) -> (u64, u64) {
        let mut ms: Vec<_> = self
            .0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|p| p.2)
            .map(|us| us / 1000)
            .collect();
        ms.sort();
        assert!(!ms.is_empty(), "no picture carried its capture time");
        (ms[ms.len() / 2], ms[ms.len() * 95 / 100])
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shared_screen_reaches_exactly_its_viewers() {
    let _machine = MACHINE.write().await;
    let _ = env_logger::builder()
        .is_test(true)
        .parse_filters("nerve_voice=info")
        .try_init();
    let server = start().await;
    let mut ana = Person::new(server.owner.clone(), TONES[0]).await;
    let mut bob = Person::new(server.member("bob").await, TONES[1]).await;
    let mut cat = Person::new(server.member("cat").await, TONES[2]).await;
    for p in [&mut ana, &mut bob, &mut cat] {
        p.join(plain());
    }
    let all = |people: &[&mut Person]| people.iter().all(|p| p.connected());
    run_until(&mut [&mut ana, &mut bob, &mut cat], "all connected", all).await;

    // Ana shares her screen with its sound; everyone sees that she does.
    let ana_id = ana.id();
    ana.share(true);
    let sees = |people: &[&mut Person]| people.iter().all(|p| p.sees_stream(ana_id));
    run_until(
        &mut [&mut ana, &mut bob, &mut cat],
        "everyone sees the stream",
        sees,
    )
    .await;

    // Bob watches; Cat doesn't.
    let asked = Instant::now();
    let bob_sees = bob.watch(ana_id);
    let cat_sees = Seen::follow(cat.call.as_ref().unwrap().0.pictures());
    // The software encoder pays for the large first picture by leaving out
    // up to about a second of the next ones (GitHub's machine: 15 to 23 fps
    // from 1.5 to 3.5 s in 3 of 7 runs). So the start is measured apart from
    // what comes after it.
    run(&mut [&mut ana, &mut bob, &mut cat], MS(1500)).await;
    let from = Instant::now();
    run(&mut [&mut ana, &mut bob, &mut cat], MS(2000)).await;
    let starting = bob_sees.fps(from);
    let from = Instant::now();
    run(&mut [&mut ana, &mut bob, &mut cat], MS(2000)).await;

    let first = bob_sees.first().expect("Bob sees Ana's screen") - asked;
    let fps = bob_sees.fps(from);
    let (median, p95) = bob_sees.delays_ms();
    println!(
        "first picture {} ms after asking; {starting:.1}, then {fps:.1} fps; \
         delay {median} ms (95%: {p95} ms)",
        first.as_millis()
    );
    assert!(first < MS(1500), "first picture took {first:?}");
    assert!(starting >= 10.0, "only {starting} fps at the start");
    assert!(fps >= expected_fps(), "only {fps} fps");
    assert_eq!(bob_sees.sizes(), [SCREEN], "full size throughout");
    assert!(median < 150, "delay {median} ms");
    assert_eq!(cat_sees.count(), 0, "Cat didn't ask to watch");

    // Bob is told how it arrives, like Ana how it goes out.
    let told = |p: &Person| p.call.as_ref().unwrap().0.arriving.clone();
    let arriving = told(&bob).expect("Bob isn't told how the stream arrives");
    println!("Bob is told: {arriving:?}");
    assert_eq!((arriving.width, arriving.height), SCREEN);
    let (told_fps, least) = (arriving.fps as f32, expected_fps());
    assert!(told_fps >= least && told_fps <= 40.0, "{arriving:?}");
    assert_eq!((told(&ana), told(&cat)), (None, None));

    // The sound comes with it, left and right kept apart; only for Bob.
    assert!(bob.devices.heard_on(LEFT, TONES[0], from) > 0.9);
    assert!(bob.devices.heard_on(RIGHT, TONES[2], from) > 0.9);
    assert!(bob.devices.heard_on(LEFT, TONES[2], from) < 0.05);
    assert!(bob.devices.heard_on(RIGHT, TONES[0], from) < 0.05);
    assert_eq!(cat.devices.heard(TONES[0], from), 0.0);
    assert_eq!(
        ana.devices.heard(TONES[0], from),
        0.0,
        "Ana doesn't hear her own screen"
    );

    // Bob turns the stream down, just for himself, and up again.
    for (volume, expected) in [(0.0, 0.0..=0.0), (1.0, 0.9..=1.0)] {
        let settings = VoiceSettings {
            stream_volume: volume,
            ..plain()
        };
        bob.call.as_ref().unwrap().0.set_settings(settings);
        run(&mut [&mut ana, &mut bob, &mut cat], MS(400)).await;
        let from = Instant::now();
        run(&mut [&mut ana, &mut bob, &mut cat], MS(400)).await;
        let heard = bob.devices.heard(TONES[0], from);
        assert!(expected.contains(&heard), "volume {volume}: heard {heard}");
    }

    // Ana stops: everyone sees it, and Bob's pictures and sound stop.
    ana.stop_sharing();
    let stopped = |people: &[&mut Person]| people.iter().all(|p| !p.sees_stream(ana_id));
    run_until(
        &mut [&mut ana, &mut bob, &mut cat],
        "the stream is over",
        stopped,
    )
    .await;
    run(&mut [&mut ana, &mut bob, &mut cat], MS(300)).await;
    let (count, from) = (bob_sees.count(), Instant::now());
    run(&mut [&mut ana, &mut bob, &mut cat], MS(700)).await;
    assert_eq!(bob_sees.count(), count, "pictures after the end");
    bob.call.as_mut().unwrap().0.watch(None);
    assert_eq!(told(&bob), None, "nothing is watched any more");
    assert_eq!(
        bob.devices.heard(TONES[0], from),
        0.0,
        "sound after the end"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_viewers_get_a_picture_quickly() {
    let _machine = MACHINE.write().await;
    let server = start().await;
    let mut ana = Person::new(server.owner.clone(), TONES[0]).await;
    let mut bob = Person::new(server.member("bob").await, TONES[1]).await;
    ana.join(plain());
    bob.join(plain());
    let all = |people: &[&mut Person]| people.iter().all(|p| p.connected());
    run_until(&mut [&mut ana, &mut bob], "both connected", all).await;
    ana.share(false);
    // Long enough that the stream's first full picture is long gone.
    run(&mut [&mut ana, &mut bob], MS(3000)).await;

    let asked = Instant::now();
    let seen = bob.watch(ana.id());
    let pictured = |_: &[&mut Person]| seen.count() > 0;
    run_until(&mut [&mut ana, &mut bob], "a picture", pictured).await;
    let first = seen.first().unwrap() - asked;
    println!("late viewer: first picture after {} ms", first.as_millis());
    assert!(first < MS(1000), "first picture took {first:?}");
}

/// Like on Discord: while nobody watches, no picture is even encoded. The
/// first viewer gets one as quickly as if the stream had been going on, and
/// so does one who comes back later. Both for WebRTC's encoder and our own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_is_sent_while_nobody_watches() {
    let _machine = MACHINE.write().await;
    let server = start().await;
    let mut ana = Person::new(server.owner.clone(), TONES[1]).await;
    let mut bob = Person::new(server.member("bob").await, TONES[1]).await;
    ana.join(plain());
    bob.join(plain());
    let all = |people: &[&mut Person]| people.iter().all(|p| p.connected());
    run_until(&mut [&mut ana, &mut bob], "both connected", all).await;
    let ana_id = ana.id();
    let call = |p: &Person| -> (Option<usize>, bool) {
        let (call, _) = p.call.as_ref().unwrap();
        let viewers = call.viewers.as_ref().map(Vec::len);
        (viewers, call.sending.is_some())
    };

    for own_encoder in [false, true] {
        let wanted = Counted::default();
        let card = PretendedCard::default();
        ana.share_this(Share {
            screen: Box::new(wanted.clone()),
            sound: Some(Box::new(FakeSound)),
            quality: QUALITY,
            encoders: own_encoder.then(|| Arc::new(card.clone()) as Arc<dyn Encoders>),
        });
        let alone = |people: &[&mut Person]| call(people[0]).0 == Some(0) && wanted.count() > 0;
        run_until(&mut [&mut ana, &mut bob], "nobody watches", alone).await;

        let (mut firsts, mut sounds) = (Vec::new(), Vec::new());
        for visit in ["first", "second"] {
            // What was in the works when the last viewer went may still count.
            run(&mut [&mut ana, &mut bob], MS(300)).await;
            let (before, encoded) = (wanted.count(), card.encoded());
            // Whoever shares sees it all the same, and that changes nothing.
            let mirror = ana.call.as_ref().unwrap().0.mirror();
            let mut own = mirror.pictures();
            for _ in 0..10 {
                own.mark_unchanged();
                mirror.ask(180, MS(0));
                run(&mut [&mut ana, &mut bob], MS(250)).await;
                let picture = own.borrow_and_update().clone();
                let size = picture.map(|p| (p.width, p.height));
                assert_eq!(size, Some((320, 180)), "{visit} visit: your own");
            }
            assert_eq!(wanted.count(), before, "pictures for nobody");
            assert_eq!(card.encoded(), encoded, "encoded for nobody");
            assert_eq!(call(&ana), (Some(0), false), "{visit} visit");

            let asked = Instant::now();
            let seen = bob.watch(ana_id);
            let pictured = |_: &[&mut Person]| seen.count() > 0;
            run_until(&mut [&mut ana, &mut bob], "a picture", pictured).await;
            let first = seen.first().unwrap() - asked;
            assert!(
                first < MS(1000),
                "{visit} visit: first picture took {first:?}"
            );
            firsts.push(first.as_millis());
            run(&mut [&mut ana, &mut bob], MS(500)).await;
            // It came 0.8 s after the picture once it had paused twice.
            let sound = bob.devices.first_heard(TONES[0], asked);
            let sound = sound.expect("the stream's sound") - asked;
            assert!(sound < MS(500), "{visit} visit: sound after {sound:?}");
            sounds.push(sound.as_millis());
            let from = Instant::now();
            run(&mut [&mut ana, &mut bob], MS(2500)).await;
            let (fps, heard) = (seen.fps(from), bob.devices.heard(TONES[0], from));
            let fewest = seen.fewest_at_the_start();
            println!(
                "own encoder {own_encoder}, {visit} visit: {fps:.1} fps, at least {fewest} \
                 pictures each half second, sound {heard:.2}"
            );
            assert!(fps >= 10.0, "{visit} visit: only {fps} fps");
            // It began with 3 to 9, and with whole seconds without any.
            assert!(
                fewest as f32 >= expected_fps() / 2.0 * 0.8,
                "{visit} visit: only {fewest} pictures in half a second at the start"
            );
            assert!(heard > 0.9, "{visit} visit: heard only {heard}");
            assert_eq!(call(&ana), (Some(1), true), "{visit} visit");

            bob.call.as_mut().unwrap().0.watch(None);
            let alone = |people: &[&mut Person]| call(people[0]).0 == Some(0);
            run_until(&mut [&mut ana, &mut bob], "nobody watches", alone).await;
        }
        println!(
            "own encoder {own_encoder}: first pictures after {firsts:?} ms, sound after {sounds:?}"
        );
        ana.stop_sharing();
        run(&mut [&mut ana, &mut bob], MS(300)).await;
    }
}

/// The landscape, counting the pictures that were of any use.
#[derive(Clone, Default)]
struct Counted(Arc<std::sync::atomic::AtomicU32>);

impl Counted {
    fn count(&self) -> u32 {
        self.0.load(Ordering::Relaxed)
    }
}

impl ScreenSource for Counted {
    fn start(self: Box<Self>, sink: FrameSink) -> anyhow::Result<Box<dyn Send>> {
        let wants = sink.clone();
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = Stop(stopped.clone());
        std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                let wanted = wants.wanted() == Wanted::ForViewers;
                self.0.fetch_add(wanted as u32, Ordering::Relaxed);
                std::thread::sleep(Duration::from_secs(1) / QUALITY.fps);
            }
        });
        Ok(Box::new((stop, Box::new(FakeScreen).start(sink)?)))
    }
}

/// A still page on a 4K screen.
struct BigScreen;

impl ScreenSource for BigScreen {
    fn start(self: Box<Self>, sink: FrameSink) -> anyhow::Result<Box<dyn Send>> {
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = Stop(stopped.clone());
        std::thread::spawn(move || {
            let (w, h) = (3840, 2160);
            let page = vec![200; w * h * 4];
            while !stopped.load(Ordering::Relaxed) {
                sink.push_bgra(&page, w as u32 * 4, w as u32, h as u32);
                std::thread::sleep(MS(50));
            }
        });
        Ok(Box::new(stop))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bigger_screen_arrives_in_the_chosen_size() {
    let _machine = MACHINE.write().await;
    let server = start().await;
    let mut ana = Person::new(server.owner.clone(), TONES[0]).await;
    let mut bob = Person::new(server.member("bob").await, TONES[1]).await;
    ana.join(plain());
    bob.join(plain());
    let all = |people: &[&mut Person]| people.iter().all(|p| p.connected());
    run_until(&mut [&mut ana, &mut bob], "both connected", all).await;

    for (quality, size) in [
        (Quality::QUAD_HD_60, (2560, 1440)),
        (Quality::FULL_HD_60, (1920, 1080)),
        (Quality::QUAD_HD_30, (2560, 1440)),
    ] {
        ana.share_this(Share {
            screen: Box::new(BigScreen),
            sound: None,
            quality,
            encoders: None,
        });
        let seen = bob.watch(ana.id());
        let arrived = |_: &[&mut Person]| seen.count() > 5 && seen.sizes().last() == Some(&size);
        run_until(&mut [&mut ana, &mut bob], "the right size", arrived).await;
        ana.stop_sharing();
        bob.call.as_mut().unwrap().0.watch(None);
        run(&mut [&mut ana, &mut bob], MS(300)).await;
    }
}

/// WebRTC's idea of what the network takes sinks while only voice goes out;
/// the next stream must not have to live with that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_next_stream_starts_as_well_as_the_first() {
    let _machine = MACHINE.write().await;
    let server = start().await;
    let mut ana = Person::new(server.owner.clone(), TONES[0]).await;
    let mut bob = Person::new(server.member("bob").await, TONES[1]).await;
    ana.join(plain());
    bob.join(plain());
    let all = |people: &[&mut Person]| people.iter().all(|p| p.connected());
    run_until(&mut [&mut ana, &mut bob], "both connected", all).await;

    let ana_id = ana.id();
    let mut detail = Vec::new();
    for round in ["first", "next"] {
        // Seen on a real network; on this computer it only sinks sometimes.
        if round == "next" {
            ana.call.as_ref().unwrap().0.pretend_network(90_000);
        }
        ana.share(true);
        let sees = |people: &[&mut Person]| people.iter().all(|p| p.sees_stream(ana_id));
        run_until(&mut [&mut ana, &mut bob], "the stream", sees).await;
        let seen = bob.watch(ana_id);
        let pictured = |_: &[&mut Person]| seen.count() > 0;
        run_until(&mut [&mut ana, &mut bob], "a picture", pictured).await;
        let from = Instant::now();
        run(&mut [&mut ana, &mut bob], MS(2000)).await;
        let fps = seen.fps(from);
        detail.push(seen.detail());
        println!("{round} stream: {fps:.1} fps in its first 2 s, then detail {detail:.2?}");
        // The software encoder takes a moment to get going again (25.5 fps at
        // worst on a fast Mac); what this is about were 6 fps.
        assert!(
            fps >= expected_fps() * 0.8,
            "{round} stream: only {fps} fps"
        );

        ana.stop_sharing();
        bob.call.as_mut().unwrap().0.watch(None);
        run(&mut [&mut ana, &mut bob], MS(4000)).await;
    }
    assert!(
        detail[1] > detail[0] * 0.5,
        "the next stream is blurry: {detail:.2?}"
    );
}

/// Stands in for a graphics card, on every system: whatever it is told to
/// encode, out come the pictures of a short clip (640x360), over and over.
#[derive(Clone, Default)]
struct PretendedCard(Arc<CardState>);

#[derive(Default)]
struct CardState {
    /// The sizes it was opened for.
    opened: Mutex<Vec<(u32, u32)>>,
    /// Brightness in the middle of the last picture it got.
    middle: Mutex<u8>,
    encoded: std::sync::atomic::AtomicU32,
    full_asked: std::sync::atomic::AtomicU32,
    bitrate: std::sync::atomic::AtomicU32,
    broken: AtomicBool,
}

struct OpenCard {
    card: PretendedCard,
    format: Format,
    /// The next picture of the clip, and who gets it.
    out: Mutex<(usize, OnEvent)>,
}

/// Each picture of the clip; the first is a full one, with its headers.
static CLIP: std::sync::LazyLock<Vec<&[u8]>> = std::sync::LazyLock::new(|| {
    let clip: &[u8] = include_bytes!("clip.h264");
    // A picture is a part of type 1 (changes) or 5 (full), after 0, 0, 0, 1.
    let mut starts: Vec<usize> = (0..clip.len() - 4)
        .filter(|at| clip[*at..].starts_with(&[0, 0, 1]) && matches!(clip[at + 3] & 31, 1 | 5))
        .map(|at| {
            if at > 0 && clip[at - 1] == 0 {
                at - 1
            } else {
                at
            }
        })
        .collect();
    starts[0] = 0;
    let ends = starts[1..].iter().copied().chain([clip.len()]);
    starts.iter().zip(ends).map(|(a, b)| &clip[*a..b]).collect()
});

impl PretendedCard {
    fn encoded(&self) -> u32 {
        self.0.encoded.load(Ordering::Relaxed)
    }
}

impl Encoders for PretendedCard {
    fn name(&self) -> &str {
        "Pretended card"
    }

    fn on_graphics_card(&self) -> bool {
        true
    }

    fn open(&self, format: Format, on_event: OnEvent) -> anyhow::Result<Box<dyn Encode>> {
        let size = (format.width, format.height);
        self.0.opened.lock().unwrap().push(size);
        Ok(Box::new(OpenCard {
            card: self.clone(),
            format,
            out: Mutex::new((0, on_event)),
        }))
    }
}

impl Encode for OpenCard {
    fn encode(&self, picture: Fill, time_us: i64, full: bool) {
        let mut nv12 = vec![0; self.format.picture_size()];
        picture(&mut nv12);
        let (w, h) = (self.format.width as usize, self.format.height as usize);
        let card = &self.card.0;
        card.encoded.fetch_add(1, Ordering::Relaxed);
        *card.middle.lock().unwrap() = nv12[h / 2 * w + w / 2];
        let mut out = self.out.lock().unwrap();
        if card.broken.load(Ordering::Relaxed) {
            return out.1(Event::Failed("pretended failure".into()));
        }
        if full {
            card.full_asked.fetch_add(1, Ordering::Relaxed);
        }
        let n = if full { 0 } else { out.0 };
        out.0 = (n + 1) % CLIP.len();
        out.1(Event::Picture(Encoded {
            data: CLIP[n].to_vec(),
            full: n == 0,
            time_us,
        }));
    }

    fn set_bitrate(&self, bitrate: u32) {
        self.card.0.bitrate.store(bitrate, Ordering::Relaxed);
    }
}

/// A window that the test can resize.
struct Window(Arc<Mutex<(u32, u32)>>);

impl ScreenSource for Window {
    fn start(self: Box<Self>, sink: FrameSink) -> anyhow::Result<Box<dyn Send>> {
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = Stop(stopped.clone());
        std::thread::spawn(move || {
            let start = Instant::now();
            for n in 1u32.. {
                if stopped.load(Ordering::Relaxed) {
                    return;
                }
                let (w, h) = *self.0.lock().unwrap();
                let page = vec![255; (w * h * 4) as usize];
                sink.push_bgra(&page, w * 4, w, h);
                let next = start + Duration::from_secs(n as u64) / QUALITY.fps;
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        });
        Ok(Box::new(stop))
    }
}

/// The way Windows goes: the graphics card encodes outside of WebRTC, which
/// only sends the result. If the card fails, WebRTC encodes after all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pictures_from_our_own_encoder_reach_viewers() {
    assert_eq!(CLIP.len(), 60);
    let _machine = MACHINE.write().await;
    let server = start().await;
    let mut ana = Person::new(server.owner.clone(), TONES[0]).await;
    let mut bob = Person::new(server.member("bob").await, TONES[1]).await;
    let mut cat = Person::new(server.member("cat").await, TONES[2]).await;
    ana.join(plain());
    bob.join(plain());
    cat.join(plain());
    let all = |people: &[&mut Person]| people.iter().all(|p| p.connected());
    run_until(&mut [&mut ana, &mut bob, &mut cat], "all connected", all).await;

    let card = PretendedCard::default();
    let size = Arc::new(Mutex::new((1280, 720)));
    ana.share_this(Share {
        screen: Box::new(Window(size.clone())),
        sound: None,
        quality: QUALITY,
        encoders: Some(Arc::new(card.clone())),
    });
    let ana_id = ana.id();
    let asked = Instant::now();
    let seen = bob.watch(ana_id);
    let pictured = |_: &[&mut Person]| seen.count() > 0;
    run_until(&mut [&mut ana, &mut bob, &mut cat], "a picture", pictured).await;
    let first = seen.first().unwrap() - asked;
    run(&mut [&mut ana, &mut bob, &mut cat], MS(500)).await;
    let from = Instant::now();
    run(&mut [&mut ana, &mut bob, &mut cat], MS(3000)).await;
    let (fps, (delay, worst)) = (seen.fps(from), seen.delays_ms());
    println!(
        "own encoder: first picture after {first:?}, {fps:.1} fps, {delay} ms late (95%: {worst})"
    );
    assert!(first < MS(1500), "first picture took {first:?}");
    assert!(fps >= expected_fps(), "only {fps} fps");
    assert_eq!(
        seen.sizes(),
        [(640, 360)],
        "WebRTC encoded something itself"
    );
    assert!(
        *card.0.middle.lock().unwrap() > 230,
        "the card got no white page"
    );
    let sending = ana.call.as_ref().unwrap().0.sending.clone().expect("known");
    assert!(
        sending.on_graphics_card && sending.height == 720,
        "{sending:?}"
    );

    // Someone who comes later gets a full picture, made for them.
    let before = card.0.full_asked.load(Ordering::Relaxed);
    let asked = Instant::now();
    let late = cat.watch(ana_id);
    let pictured = |_: &[&mut Person]| late.count() > 0;
    run_until(
        &mut [&mut ana, &mut bob, &mut cat],
        "a late picture",
        pictured,
    )
    .await;
    let took = late.first().unwrap() - asked;
    println!("own encoder: late viewer sees a picture after {took:?}");
    assert!(took < MS(1000), "a late viewer waited {took:?}");
    assert!(card.0.full_asked.load(Ordering::Relaxed) > before);

    // A network that takes less: the card is told. (Said again and again,
    // because on one computer WebRTC soon finds out that it takes more.)
    let told = |people: &[&mut Person]| {
        let (call, _) = people[0].call.as_ref().unwrap();
        call.pretend_network(800_000);
        (1..1_500_000).contains(&card.0.bitrate.load(Ordering::Relaxed))
    };
    run_until(&mut [&mut ana, &mut bob, &mut cat], "a lower bitrate", told).await;

    // Resizing the window: only its last size counts.
    for width in (800..1200).step_by(40) {
        *size.lock().unwrap() = (width, 600);
        run(&mut [&mut ana, &mut bob, &mut cat], MS(50)).await;
    }
    run(&mut [&mut ana, &mut bob, &mut cat], MS(800)).await;
    assert_eq!(*card.0.opened.lock().unwrap(), [(1280, 720), (1160, 600)]);
    let from = Instant::now();
    run(&mut [&mut ana, &mut bob, &mut cat], MS(1000)).await;
    let fps = seen.fps(from);
    assert!(fps >= expected_fps(), "only {fps} fps after resizing");

    // The card fails: the stream goes on without it.
    card.0.broken.store(true, Ordering::Relaxed);
    let broke = Instant::now();
    let other = |_: &[&mut Person]| seen.sizes().last() == Some(&(1160, 600));
    run_until(
        &mut [&mut ana, &mut bob, &mut cat],
        "WebRTC's pictures",
        other,
    )
    .await;
    println!(
        "own encoder: WebRTC's took over after {:?}",
        broke.elapsed()
    );
    let from = Instant::now();
    run(&mut [&mut ana, &mut bob, &mut cat], MS(1500)).await;
    let fps = seen.fps(from);
    assert!(fps >= expected_fps(), "only {fps} fps without the card");
    assert!(ana.call.as_ref().unwrap().0.sharing.is_some());

    // And back again, with the next share.
    let card = PretendedCard::default();
    ana.share_this(Share {
        screen: Box::new(Window(size.clone())),
        sound: None,
        quality: QUALITY,
        encoders: Some(Arc::new(card)),
    });
    let card_again = |_: &[&mut Person]| seen.sizes().last() == Some(&(640, 360));
    run_until(
        &mut [&mut ana, &mut bob, &mut cat],
        "the card's pictures",
        card_again,
    )
    .await;
}

/// Sound that can't be recorded (an old Windows, say) must not cost the
/// stream: the picture goes out, and everyone learns that it's silent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_its_sound_a_screen_is_still_shared() {
    struct Broken;
    impl SoundSource for Broken {
        fn start(self: Box<Self>, _: SoundSink) -> anyhow::Result<Box<dyn Send>> {
            anyhow::bail!("no such thing here")
        }
    }

    let _machine = MACHINE.write().await;
    let server = start().await;
    let mut ana = Person::new(server.owner.clone(), TONES[0]).await;
    let mut bob = Person::new(server.member("bob").await, TONES[1]).await;
    ana.join(plain());
    bob.join(plain());
    let all = |people: &[&mut Person]| people.iter().all(|p| p.connected());
    run_until(&mut [&mut ana, &mut bob], "both connected", all).await;

    ana.expects_problem = true;
    ana.share_this(Share {
        screen: Box::new(FakeScreen),
        sound: Some(Box::new(Broken)),
        quality: QUALITY,
        encoders: None,
    });
    let ana_id = ana.id();
    let silent = |people: &[&mut Person]| {
        people.iter().all(|p| {
            let people = p.chat.in_voice(p.voice_channel());
            let ana = people.iter().find(|p| p.user.id == ana_id).unwrap();
            ana.state.stream.as_ref().is_some_and(|s| !s.sound)
        })
    };
    run_until(&mut [&mut ana, &mut bob], "marked as silent", silent).await;
    let why = "Your screen is shared without sound: no such thing here";
    assert_eq!(ana.told, [why]);

    let seen = bob.watch(ana_id);
    let pictured = |_: &[&mut Person]| seen.count() > 5;
    run_until(&mut [&mut ana, &mut bob], "pictures", pictured).await;
}

/// Like a clapperboard: the picture turns white and a tone starts at the
/// same moment, a fifth of every second. Notes when it handed them over.
#[derive(Clone)]
struct Clapper {
    start: Instant,
    white: Arc<Mutex<Vec<Instant>>>,
    tone: Arc<Mutex<Vec<Instant>>>,
}

impl Clapper {
    const QUALITY: Quality = Quality {
        fps: 60,
        ..Quality::HD_30
    };

    fn closed(&self) -> bool {
        self.start.elapsed().as_millis() % 1000 < 200
    }

    /// Call `each` on time, with whether the clapper is closed, until the
    /// returned guard goes; note in `log` when it closes.
    fn run(
        &self,
        interval: Duration,
        log: Arc<Mutex<Vec<Instant>>>,
        mut each: impl FnMut(bool) + Send + 'static,
    ) -> Box<dyn Send> {
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = Stop(stopped.clone());
        let clapper = self.clone();
        std::thread::spawn(move || {
            let (start, mut was) = (Instant::now(), true);
            for n in 1u32.. {
                if stopped.load(Ordering::Relaxed) {
                    return;
                }
                let closed = clapper.closed();
                if closed && !was {
                    log.lock().unwrap().push(Instant::now());
                }
                was = closed;
                each(closed);
                let next = start + interval * n;
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        });
        Box::new(stop)
    }
}

impl ScreenSource for Clapper {
    fn start(self: Box<Self>, sink: FrameSink) -> anyhow::Result<Box<dyn Send>> {
        let interval = Duration::from_secs(1) / Self::QUALITY.fps;
        let pictures = [0u8, 255].map(|c| vec![c; (SCREEN.0 * SCREEN.1 * 4) as usize]);
        Ok(self.run(interval, self.white.clone(), move |closed| {
            sink.push_bgra(&pictures[closed as usize], SCREEN.0 * 4, SCREEN.0, SCREEN.1)
        }))
    }
}

impl SoundSource for Clapper {
    fn start(self: Box<Self>, sink: SoundSink) -> anyhow::Result<Box<dyn Send>> {
        let mut n = 0;
        Ok(self.run(MS(10), self.tone.clone(), move |closed| {
            let volume = if closed { 12_000.0 } else { 0.0 };
            let frame: Vec<i16> = (n..n + FRAME)
                .flat_map(|i| {
                    let t = i as f32 / RATE as f32;
                    [((t * TONES[0] * std::f32::consts::TAU).sin() * volume) as i16; 2]
                })
                .collect();
            n += FRAME;
            sink.push(&frame);
        }))
    }
}

/// Lips and voice: how much later than its picture does a sound arrive?
/// People notice from about 125 ms.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn picture_and_sound_arrive_together() {
    let _machine = MACHINE.write().await;
    let server = start().await;
    let mut ana = Person::new(server.owner.clone(), TONES[1]).await;
    let mut bob = Person::new(server.member("bob").await, TONES[2]).await;
    ana.join(plain());
    bob.join(plain());
    let all = |people: &[&mut Person]| people.iter().all(|p| p.connected());
    run_until(&mut [&mut ana, &mut bob], "both connected", all).await;

    let clapper = Clapper {
        start: Instant::now(),
        white: Arc::default(),
        tone: Arc::default(),
    };
    ana.share_this(Share {
        screen: Box::new(clapper.clone()),
        sound: Some(Box::new(clapper.clone())),
        quality: Clapper::QUALITY,
        encoders: None,
    });
    let ana_id = ana.id();
    let sees = |people: &[&mut Person]| people.iter().all(|p| p.sees_stream(ana_id));
    run_until(&mut [&mut ana, &mut bob], "the stream", sees).await;
    // Watched, left alone and watched again: the clocks of picture and sound
    // stood still in between.
    for watching in [Some(ana_id), None] {
        bob.call.as_mut().unwrap().0.watch(watching);
        run(&mut [&mut ana, &mut bob], MS(2000)).await;
    }
    let (call, _) = bob.call.as_mut().unwrap();
    call.watch(Some(ana_id));
    let mut pictures = call.pictures();
    let seen_white = Arc::new(Mutex::new(Vec::new()));
    let log = seen_white.clone();
    tokio::spawn(async move {
        let mut was = true;
        while pictures.changed().await.is_ok() {
            if let Some(picture) = pictures.borrow_and_update().clone() {
                let white = picture.take().get(1).is_some_and(|green| *green > 128);
                if white && !was {
                    log.lock().unwrap().push(Instant::now());
                }
                was = white;
            }
        }
    });
    run(&mut [&mut ana, &mut bob], MS(2500)).await;
    let from = Instant::now();
    run(&mut [&mut ana, &mut bob], MS(6000)).await;

    // From handing it over to seeing and hearing it, in ms, for each clap.
    let delays = |sent: &Mutex<Vec<Instant>>, arrived: &dyn Fn(Instant) -> Option<Instant>| {
        let sent = sent.lock().unwrap();
        let mut ms: Vec<_> = sent
            .iter()
            .filter(|at| **at >= from)
            .filter_map(|at| Some((arrived(*at)? - *at).as_millis() as i64))
            .filter(|ms| *ms < 900)
            .collect();
        ms.sort_unstable();
        ms
    };
    let seen = delays(&clapper.white, &|at| {
        let seen = seen_white.lock().unwrap();
        seen.iter().find(|seen| **seen >= at).copied()
    });
    let heard = delays(&clapper.tone, &|at| bob.devices.first_heard(TONES[0], at));
    println!("picture after {seen:?} ms, sound after {heard:?} ms");
    assert!(seen.len() >= 4 && heard.len() >= 4, "claps got lost");
    let apart = heard[heard.len() / 2] - seen[seen.len() / 2];
    assert!(
        (-40..=120).contains(&apart),
        "sound {apart} ms after its picture"
    );
}
