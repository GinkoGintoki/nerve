//! Load test: fills a voice channel with simulated people, some of whom talk
//! non-stop. Watch the server's CPU and memory meanwhile. Use a throwaway
//! server: this creates accounts.
//!
//! ```sh
//! cargo run --release -p nerve-app --example crowd -- http://127.0.0.1:7900 <owner invite> 30 3 20
//! #                                                    server              code  people talking seconds
//! ```

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use nerve_app::client::{Api, Gateway, GatewayUpdate};
use nerve_app::state::Chat;
use nerve_app::voice::{Call, Switches};
use nerve_proto::ChannelKind;
use nerve_voice::devices::{AudioIo, Block, Playback};
use nerve_voice::{FRAME, NoiseSuppression, RATE, Update, VoiceSettings};

struct Fake {
    /// Voice pitch in Hz; `None` is silent. All different, so that they don't
    /// cancel each other out in the mix.
    pitch: Option<f32>,
    heard: Arc<AtomicU64>,
}

impl AudioIo for Fake {
    fn start(
        self: Box<Self>,
        blocks: mpsc::Sender<Block>,
        playback: Arc<Playback>,
    ) -> Box<dyn Send> {
        std::thread::spawn(move || {
            let start = Instant::now();
            for n in 1u32.. {
                let samples = (0..FRAME as u32)
                    .map(|i| {
                        let t = (n * FRAME as u32 + i) as f32 / RATE as f32;
                        self.pitch.map_or(1, |hz| {
                            ((t * hz * std::f32::consts::TAU).sin() * 9_000.0) as i16
                        })
                    })
                    .collect();
                let block = Block::Mic {
                    samples,
                    channels: 1,
                    rate: RATE,
                };
                if blocks.send(block).is_err() {
                    return;
                }
                let mut out = [0.0; FRAME];
                playback.fill(&mut out);
                if out.iter().any(|s| s.abs() > 0.05) {
                    self.heard.fetch_add(1, Ordering::Relaxed);
                }
                let next = start + Duration::from_millis(10) * n;
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        });
        Box::new(())
    }
}

async fn person(api: Api, pitch: Option<f32>, heard: Arc<AtomicU64>, connected: Arc<AtomicU64>) {
    let runtime = tokio::runtime::Handle::current();
    let token = api.token().unwrap().to_owned();
    let (gateway, mut events) = Gateway::spawn(&runtime, api.gateway_url(), token);
    let mut chat = Chat::default();
    while chat.me.is_none() {
        if let Some(GatewayUpdate::Event(event)) = events.recv().await {
            chat.apply(*event);
        }
    }
    let channels = chat.channels();
    let voice = channels.iter().find(|c| c.kind == ChannelKind::Voice);
    let settings = VoiceSettings {
        echo_cancellation: false,
        noise_suppression: NoiseSuppression::Off,
        auto_gain: false,
        ..Default::default()
    };
    let channel = voice.expect("a voice channel").id;
    let switches = Switches::default();
    let io = Box::new(Fake { pitch, heard });
    let (mut call, mut updates) = Call::join(
        &runtime, &api, &gateway, &chat, channel, switches, settings, io,
    )
    .expect("join");
    loop {
        tokio::select! {
            Some(event) = events.recv() => if let GatewayUpdate::Event(event) = event {
                chat.apply((*event).clone());
                call.event(&event, &chat).expect("still in the call");
            },
            Some(update) = updates.recv() => {
                if update == Update::Connected(true) {
                    connected.fetch_add(1, Ordering::Relaxed);
                }
                call.update(update, &gateway).expect("works");
            }
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let [_, server, invite, people, talking, seconds] = args.as_slice() else {
        anyhow::bail!("usage: crowd <server> <owner invite> <people> <talking> <seconds>");
    };
    let (people, talking): (usize, usize) = (people.parse()?, talking.parse()?);
    let api = Api::new(server)?;
    let owner = api.register(invite, "owner", None, "password1").await?;
    let owner = api.clone().with_token(owner.token);
    let connected = Arc::new(AtomicU64::new(0));
    let mut heard = Vec::new();
    for n in 0..people {
        let code = owner.create_invite().await?.code;
        let name = format!("p{n:02}");
        let auth = api.register(&code, &name, None, "password1").await?;
        let count = Arc::new(AtomicU64::new(0));
        heard.push(count.clone());
        let api = api.clone().with_token(auth.token);
        let pitch = (n < talking).then_some(200.0 + 70.0 * n as f32);
        tokio::spawn(person(api, pitch, count, connected.clone()));
    }
    while connected.load(Ordering::Relaxed) < people as u64 {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    println!("all {people} connected, {talking} talking");
    tokio::time::sleep(Duration::from_secs(3)).await;
    let before: Vec<u64> = heard.iter().map(|h| h.load(Ordering::Relaxed)).collect();
    let seconds: u64 = seconds.parse()?;
    tokio::time::sleep(Duration::from_secs(seconds)).await;
    let expected = (seconds * 100) as f64;
    let worst = heard
        .iter()
        .zip(before)
        .map(|(h, b)| (h.load(Ordering::Relaxed) - b) as f64 / expected)
        .fold(f64::MAX, f64::min);
    println!(
        "worst listener heard sound {:.1} % of the time",
        worst * 100.0
    );
    std::process::exit(0)
}
