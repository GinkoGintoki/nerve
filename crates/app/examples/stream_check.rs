//! Measures a stream end to end on this computer: one person shares moving
//! pictures, another watches them through a real server, and the result says
//! how many pictures arrive and how evenly.
//!
//! ```sh
//! cargo run --release -p nerve-app --example stream_check -- 720p30 film 10
//! ```
//!
//! What to send: `720p30`, `1080p60`, `1440p30` or `1440p60`. What it shows:
//! `film` (fine detail that all moves, like a game or a video), `slide` (big
//! stripes sliding, easy to compress) or `still` (a page with a blinking
//! cursor). The screen is 1920x1080, or 2560x1440 for 1440p.
//! On Linux it also says what the call costs without a stream, with one that
//! nobody watches, and with a viewer (everything together: both apps and the
//! server).
//! `RUST_LOG=nerve_voice=info` adds WebRTC's own numbers, and
//! `NERVE_VIDEO_ENCODER=software` skips the graphics card.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use nerve_app::client::{Api, Gateway, GatewayUpdate};
use nerve_app::state::Chat;
use nerve_app::voice::{Call, Switches};
use nerve_proto::{ChannelKind, StreamInfo, UserId};
use nerve_server::{AppState, db::Db};
use nerve_voice::devices::{AudioIo, Block, Playback};
use nerve_voice::stream::{FrameSink, Quality, ScreenSource, Share};
use nerve_voice::{FRAME, RATE, Update, VoiceSettings};
use tokio::sync::mpsc::UnboundedReceiver;

/// The shared screen's size.
type Size = (usize, usize);

/// No speakers, and a microphone that hears a faint hiss.
struct Silence;

impl AudioIo for Silence {
    fn start(self: Box<Self>, blocks: mpsc::Sender<Block>, _: Arc<Playback>) -> Box<dyn Send> {
        std::thread::spawn(move || {
            let start = Instant::now();
            for n in 1u32.. {
                let block = Block::Mic {
                    samples: (0..FRAME as u32).map(|i| ((n + i) % 3) as i16).collect(),
                    channels: 1,
                    rate: RATE,
                };
                if blocks.send(block).is_err() {
                    return;
                }
                let next = start + Duration::from_millis(10) * n;
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        });
        Box::new(())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Motion {
    Film,
    Slide,
    Still,
}

struct Pictures {
    size: Size,
    motion: Motion,
    fps: u32,
    back: Vec<u8>,
    front: Vec<u8>,
}

impl Pictures {
    fn new(size: Size, motion: Motion, fps: u32) -> Self {
        Self {
            size,
            motion,
            fps,
            back: world(size, motion, 1),
            front: world(size, motion, 9),
        }
    }
}

struct Stop(Arc<AtomicBool>);

impl Drop for Stop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Smooth random values between 0 and 255, `cell` pixels apart.
fn noise(x: usize, y: usize, cell: usize, seed: u32) -> f32 {
    let corner = |x: usize, y: usize| {
        let mut h = (x as u32).wrapping_mul(0x9E37_79B1)
            ^ (y as u32).wrapping_mul(0x85EB_CA77)
            ^ seed.wrapping_mul(0xC2B2_AE3D);
        h = (h ^ (h >> 15)).wrapping_mul(0x2C1B_3C6D);
        h = (h ^ (h >> 12)).wrapping_mul(0x297A_2D39);
        ((h ^ (h >> 15)) & 255) as f32
    };
    let (cx, cy) = (x / cell, y / cell);
    let (fx, fy) = (
        (x % cell) as f32 / cell as f32,
        (y % cell) as f32 / cell as f32,
    );
    let top = corner(cx, cy) * (1.0 - fx) + corner(cx + 1, cy) * fx;
    let bottom = corner(cx, cy + 1) * (1.0 - fx) + corner(cx + 1, cy + 1) * fx;
    top * (1.0 - fy) + bottom * fy
}

/// A picture twice as wide and high as the screen, to move around in.
fn world(size: Size, motion: Motion, seed: u32) -> Vec<u8> {
    let (w, h) = (size.0 * 2, size.1 * 2);
    let mut world = vec![255u8; w * h * 4];
    for (i, px) in world.chunks_exact_mut(4).enumerate() {
        let (x, y) = (i % w, i / w);
        let [b, g, r] = match motion {
            Motion::Film => {
                let base = noise(x, y, 180, seed) * 0.5 + noise(x, y, 40, seed + 1) * 0.3;
                let fine = noise(x, y, 5, seed + 2) * 0.2;
                let tint = noise(x, y, 300, seed + 3) * 0.3;
                [base + fine, (base + fine) * 0.9, base * 0.7 + tint]
            }
            Motion::Slide => [
                (x / 120 % 2 * 180) as f32,
                (y * 255 / h) as f32,
                (x / 240 % 3 * 80) as f32,
            ],
            // Lines of "text" on white.
            Motion::Still => {
                let ink = y % 24 > 8 && y % 24 < 20 && noise(x, y, 3, seed) > 150.0;
                [if ink { 30.0 } else { 245.0 }; 3]
            }
        };
        px[..3].copy_from_slice(&[b as u8, g as u8, r as u8]);
    }
    world
}

impl ScreenSource for Pictures {
    fn start(self: Box<Self>, sink: FrameSink) -> anyhow::Result<Box<dyn Send>> {
        let (w, h) = self.size;
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        std::thread::spawn(move || {
            let mut picture = vec![0u8; w * h * 4];
            let start = Instant::now();
            for n in 0u32.. {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let t = n as f32 / self.fps as f32;
                // Where a layer's window into its world is at time `t`.
                let place = |fx: f32, fy: f32| {
                    let x = ((t * fx).sin() * 0.5 + 0.5) * (w - 1) as f32;
                    let y = ((t * fy).cos() * 0.5 + 0.5) * (h - 1) as f32;
                    (x as usize, y as usize)
                };
                let (bx, by) = match self.motion {
                    Motion::Film => place(0.9, 0.7),
                    Motion::Slide => ((t * 360.0) as usize % w, 0),
                    Motion::Still => (0, 0),
                };
                for (row, out) in picture.chunks_exact_mut(w * 4).enumerate() {
                    let from = ((row + by) * w * 2 + bx) * 4;
                    out.copy_from_slice(&self.back[from..from + w * 4]);
                }
                if self.motion == Motion::Film {
                    // Something big passing in front, the other way.
                    let (fx, fy) = place(-1.3, 1.1);
                    for row in h / 3..h * 5 / 6 {
                        let from = ((row + fy) * w * 2 + fx) * 4;
                        let at = (row * w + w / 4) * 4;
                        picture[at..at + w * 2].copy_from_slice(&self.front[from..from + w * 2]);
                    }
                }
                if self.motion == Motion::Still && ((t * 2.0) as u32).is_multiple_of(2) {
                    for row in 200..220 {
                        let at = (row * w + 300) * 4;
                        picture[at..at + 8].fill(0);
                    }
                }
                sink.push_bgra(&picture, (w * 4) as u32, w as u32, h as u32);
                let next = start + Duration::from_secs(n as u64 + 1) / self.fps;
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        });
        Ok(Box::new(Stop(stopped)))
    }
}

/// One person's app, minus the window.
struct Person {
    api: Api,
    gateway: Gateway,
    events: UnboundedReceiver<GatewayUpdate>,
    chat: Chat,
    call: Option<(Call, UnboundedReceiver<Update>)>,
}

impl Person {
    async fn new(api: Api) -> anyhow::Result<Self> {
        let token = api.token().unwrap_or_default().to_owned();
        let runtime = tokio::runtime::Handle::current();
        let (gateway, events) = Gateway::spawn(&runtime, api.gateway_url(), token);
        let chat = Chat::default();
        let mut person = Self {
            api,
            gateway,
            events,
            chat,
            call: None,
        };
        while person.chat.me.is_none() {
            person.step().await?;
        }
        let channels = person.chat.channels();
        let voice = channels.iter().find(|c| c.kind == ChannelKind::Voice);
        person.call = Some(Call::join(
            &runtime,
            &person.api,
            &person.gateway,
            &person.chat,
            voice.map(|c| c.id).unwrap_or_default(),
            Switches::default(),
            VoiceSettings::default(),
            Box::new(Silence),
        )?);
        Ok(person)
    }

    async fn step(&mut self) -> anyhow::Result<()> {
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
                        call.event(&event, &self.chat).map_err(|e| anyhow::anyhow!("{e:?}"))?;
                    }
                }
            }
            update = engine => {
                let (Some((call, _)), Some(update)) = (&mut self.call, update) else {
                    anyhow::bail!("the call ended");
                };
                let hint = call.update(update, &self.gateway).map_err(|e| anyhow::anyhow!("{e:?}"))?;
                if let Some(hint) = hint {
                    println!("{hint}");
                }
            }
        }
        Ok(())
    }

    fn id(&self) -> UserId {
        self.chat.me_id().unwrap_or_default()
    }

    fn call(&mut self) -> &mut Call {
        &mut self.call.as_mut().expect("joined").0
    }

    fn share(&mut self, share: Share, info: StreamInfo) {
        let (call, _) = self.call.as_mut().expect("joined");
        call.share(Some((share, info)), &self.gateway);
    }
}

async fn run(a: &mut Person, b: &mut Person, time: Duration) -> anyhow::Result<()> {
    let end = tokio::time::sleep(time);
    tokio::pin!(end);
    loop {
        tokio::select! {
            _ = &mut end => return Ok(()),
            r = a.step() => r?,
            r = b.step() => r?,
        }
    }
}

/// Processor seconds and network bytes that this program used so far. (Of
/// the network it counts what goes from this computer to itself.)
fn used() -> Option<(f64, u64)> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // After the name, which may contain anything: user and system time are
    // the 12th and 13th field, in hundredths.
    let fields: Vec<_> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    let ticks = fields.get(11)?.parse::<f64>().ok()? + fields.get(12)?.parse::<f64>().ok()?;
    let network = std::fs::read_to_string("/proc/net/dev").ok()?;
    let own = network.lines().find_map(|l| l.trim().strip_prefix("lo:"))?;
    let bytes = own.split_whitespace().next()?.parse().ok()?;
    Some((ticks / 100.0, bytes))
}

/// What everything costs while the two carry on for `time`.
async fn cost(a: &mut Person, b: &mut Person, time: Duration, what: &str) -> anyhow::Result<()> {
    let (before, start) = (used(), Instant::now());
    run(a, b, time).await?;
    let seconds = start.elapsed().as_secs_f64();
    if let (Some(before), Some(after)) = (before, used()) {
        println!(
            "{what}: {:.0}% of a core, {:.0} kbit/s",
            (after.0 - before.0) / seconds * 100.0,
            (after.1 - before.1) as f64 * 8.0 / seconds / 1000.0
        );
    }
    Ok(())
}

/// The middle value, the one 95% stay below, and the largest, in ms.
fn spread(mut ms: Vec<f64>) -> String {
    if ms.is_empty() {
        return "nothing".into();
    }
    ms.sort_by(f64::total_cmp);
    let at = |part: f64| ms[((ms.len() - 1) as f64 * part) as usize];
    format!(
        "{:.1} ms (95%: {:.1}, longest {:.1})",
        at(0.5),
        at(0.95),
        at(1.0)
    )
}

/// How close what arrived is to what was shared (PSNR of the green channel),
/// away from the blinking cursor.
fn likeness((w, h): Size, world: &[u8], got: &[u8]) -> f64 {
    let mut error = 0.0;
    let rows = 240..h;
    for row in rows.clone() {
        for x in 0..w {
            let sent = world[(row * w * 2 + x) * 4 + 1] as f64;
            error += (sent - got[(row * w + x) * 4 + 1] as f64).powi(2);
        }
    }
    let mean = error / (rows.len() * w) as f64;
    10.0 * (255.0f64.powi(2) / mean.max(1e-9)).log10()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |n: usize, default: &'static str| args.get(n).map_or(default, |a| a.as_str());
    let (quality, screen) = match arg(0, "720p30") {
        "1440p60" => (Quality::QUAD_HD_60, (2560, 1440)),
        "1440p30" => (Quality::QUAD_HD_30, (2560, 1440)),
        "1080p60" => (Quality::FULL_HD_60, (1920, 1080)),
        "720p30" => (Quality::HD_30, (1920, 1080)),
        other => anyhow::bail!("unknown quality {other}"),
    };
    let motion = match arg(1, "film") {
        "film" => Motion::Film,
        "slide" => Motion::Slide,
        "still" => Motion::Still,
        other => anyhow::bail!("unknown pictures {other}"),
    };
    let seconds: u64 = arg(2, "10").parse()?;

    let db = Db::open_in_memory()?;
    let invite = nerve_server::owner_invite_if_needed(&db)
        .await?
        .expect("a new server");
    // On Windows WebRTC only reaches a server on the same computer at its
    // network address.
    let listen = if cfg!(windows) {
        "0.0.0.0:0"
    } else {
        "127.0.0.1:0"
    };
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let address = format!("127.0.0.1:{}", listener.local_addr()?.port());
    let forever = std::future::pending::<()>();
    tokio::spawn(nerve_server::serve(listener, AppState::new(db), forever));
    let api = Api::new(&address)?;
    let ana = api.register(&invite, "ana", None, "password1").await?;
    let ana = api.clone().with_token(ana.token);
    let code = ana.create_invite().await?.code;
    let bob = api.register(&code, "bob", None, "password1").await?;
    let fps = quality.fps;
    // Drawn first: it takes a while.
    let pictures = Pictures::new(screen, motion, fps);
    let mut bob = Person::new(api.with_token(bob.token)).await?;
    let mut ana = Person::new(ana).await?;
    run(&mut ana, &mut bob, Duration::from_secs(1)).await?;
    let while_ = Duration::from_secs(5);
    cost(&mut ana, &mut bob, while_, "without a stream").await?;

    let share = Share {
        screen: Box::new(pictures),
        sound: None,
        quality,
        encoders: None,
    };
    let info = StreamInfo {
        title: "Test".into(),
        sound: false,
    };
    ana.share(share, info);
    run(&mut ana, &mut bob, Duration::from_secs(2)).await?;
    cost(&mut ana, &mut bob, while_, "nobody watches").await?;
    let who = ana.id();
    let asked = Instant::now();
    bob.call().watch(Some(who));
    let mut pictures = bob.call().pictures();
    let (tx, rx) = mpsc::channel();
    let last = Arc::new(Mutex::new(Vec::new()));
    let newest = last.clone();
    tokio::spawn(async move {
        while pictures.changed().await.is_ok() {
            let picture = pictures.borrow_and_update().clone();
            if let Some(p) = picture {
                let _ = tx.send((Instant::now(), p.delay_us.unwrap_or(0), (p.width, p.height)));
                *newest.lock().unwrap() = p.take();
            }
        }
    });
    // The start by itself, then what comes after it.
    run(&mut ana, &mut bob, Duration::from_secs(4)).await?;
    let starting: Vec<Instant> = rx.try_iter().map(|s| s.0).collect();
    if let Some(first) = starting.first() {
        let mut halves = [0; 8];
        for at in &starting {
            let half = (*at - *first).as_millis() / 500;
            halves[(half as usize).min(7)] += 1;
        }
        let gaps = starting.windows(2).map(|w| w[1] - w[0]);
        println!(
            "start: first picture after {} ms, then per half second {halves:?}, longest gap {} ms",
            (*first - asked).as_millis(),
            gaps.max().unwrap_or_default().as_millis()
        );
    }
    let while_ = Duration::from_secs(seconds);
    cost(&mut ana, &mut bob, while_, "with a viewer").await?;

    let seen: Vec<_> = rx.try_iter().collect();
    let size = seen.last().map(|s| s.2).unwrap_or_default();
    let delays = seen.iter().map(|s| s.1 as f64 / 1000.0).collect();
    let gaps: Vec<f64> = seen
        .windows(2)
        .map(|w| (w[1].0 - w[0].0).as_secs_f64() * 1000.0)
        .collect();
    let even = 1000.0 / fps as f64;
    let hitches = gaps.iter().filter(|g| **g > even * 1.5).count();
    println!(
        "{}x{}: {:.1} of {fps} fps; time between pictures {} where {even:.1} is even; \
         {hitches} hitches in {seconds} s; delay {}",
        size.0,
        size.1,
        seen.len() as f64 / seconds as f64,
        spread(gaps),
        spread(delays),
    );
    if motion == Motion::Still && (size.0 as usize, size.1 as usize) == screen {
        println!(
            "text likeness {:.1} dB (above 35 looks sharp)",
            likeness(screen, &world(screen, motion, 1), &last.lock().unwrap())
        );
    }
    anyhow::ensure!(!seen.is_empty(), "no picture arrived");
    Ok(())
}
