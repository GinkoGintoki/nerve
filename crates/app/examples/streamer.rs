//! A stand-in streamer for trying screen sharing alone: joins a voice channel
//! (muted) and shares a moving test picture with stereo sound — a low tone on
//! the left and a high one on the right, taking turns.
//!
//! ```sh
//! cargo run --release -p nerve-app --example streamer -- http://127.0.0.1:7878 stella password1
//! # no account yet? add an invite code:
//! cargo run --release -p nerve-app --example streamer -- http://127.0.0.1:7878 stella password1 p4hktykpjw
//! ```

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use nerve_app::client::{Api, Gateway, GatewayUpdate};
use nerve_app::state::{Change, Chat};
use nerve_app::voice::{Call, Switches};
use nerve_proto::{ChannelKind, StreamInfo};
use nerve_voice::devices::{AudioIo, Block, Playback};
use nerve_voice::stream::{FrameSink, Quality, ScreenSource, Share, SoundSink, SoundSource};
use nerve_voice::{FRAME, RATE, Update, VoiceSettings};
use tokio::sync::mpsc::UnboundedReceiver;

const QUALITY: Quality = Quality::FULL_HD_60;
const SIZE: (usize, usize) = (1920, 1080);

/// No speakers, and a microphone that hears only a faint hiss (exact
/// silence would look like a broken microphone).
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

struct Stop(Arc<AtomicBool>);

impl Drop for Stop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Colored stripes sliding left, and a white square bouncing around.
struct TestPicture;

impl ScreenSource for TestPicture {
    fn start(self: Box<Self>, sink: FrameSink) -> anyhow::Result<Box<dyn Send>> {
        let (w, h) = SIZE;
        let wide = w * 2;
        let mut world = vec![0u8; wide * h * 4];
        for (i, px) in world.chunks_exact_mut(4).enumerate() {
            let (x, y) = (i % wide, i / wide);
            let stripe = (x / 120) % 6;
            let colors = [
                [60, 60, 200],
                [60, 200, 60],
                [200, 60, 60],
                [200, 200, 60],
                [200, 60, 200],
                [60, 200, 200],
            ];
            let [b, g, r] = colors[stripe];
            let shade = (y * 255 / h) as u16;
            let mix = |c: u8| ((c as u16 * (255 - shade / 2)) / 255) as u8;
            px.copy_from_slice(&[mix(b), mix(g), mix(r), 255]);
        }
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        std::thread::spawn(move || {
            let mut picture = vec![0u8; w * h * 4];
            let start = Instant::now();
            let side = 160;
            for n in 0u32.. {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let shift = (n as usize * 6) % w;
                for (row, out) in picture.chunks_exact_mut(w * 4).enumerate() {
                    let from = (row * wide + shift) * 4;
                    out.copy_from_slice(&world[from..from + w * 4]);
                }
                let bounce = |t: usize, span: usize| {
                    let t = t % (2 * span);
                    if t < span { t } else { 2 * span - t }
                };
                let (bx, by) = (
                    bounce(n as usize * 9, w - side),
                    bounce(n as usize * 7, h - side),
                );
                for row in by..by + side {
                    let at = (row * w + bx) * 4;
                    picture[at..at + side * 4].fill(255);
                }
                sink.push_bgra(&picture, (w * 4) as u32, w as u32, h as u32);
                let next = start + Duration::from_secs(n as u64 + 1) / QUALITY.fps;
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        });
        Ok(Box::new(Stop(stopped)))
    }
}

/// A low tone on the left, then a high one on the right, half a second each.
struct TestSound;

impl SoundSource for TestSound {
    fn start(self: Box<Self>, sink: SoundSink) -> anyhow::Result<Box<dyn Send>> {
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        std::thread::spawn(move || {
            let start = Instant::now();
            for n in 0u64.. {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let left_turn = (n / 50) % 2 == 0;
                let mut frame = Vec::with_capacity(FRAME * 2);
                for i in 0..FRAME as u64 {
                    let t = (n * FRAME as u64 + i) as f32 / RATE as f32;
                    let (hz, side) = if left_turn { (330.0, 0) } else { (660.0, 1) };
                    let sine = (t * hz * 2.0 * std::f32::consts::PI).sin() * 6_000.0;
                    for s in 0..2 {
                        frame.push(if s == side { sine as i16 } else { 0 });
                    }
                }
                sink.push(&frame);
                let next = start + Duration::from_millis(10 * (n + 1));
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        });
        Ok(Box::new(Stop(stopped)))
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let [_, server, username, password, invite @ ..] = args.as_slice() else {
        anyhow::bail!("usage: streamer <server> <username> <password> [invite code]");
    };
    let api = Api::new(server)?;
    let auth = match invite.first() {
        Some(code) => api.register(code, username, None, password).await?,
        None => api.login(username, password).await?,
    };
    let api = api.with_token(auth.token.clone());
    let runtime = tokio::runtime::Handle::current();
    let (gateway, mut events) = Gateway::spawn(&runtime, api.gateway_url(), auth.token);

    let mut chat = Chat::default();
    let mut call: Option<(Call, UnboundedReceiver<Update>)> = None;
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Some(GatewayUpdate::Event(event)) => {
                    if chat.apply((*event).clone()) == Change::Everything {
                        let channel = chat
                            .channels()
                            .iter()
                            .find(|c| c.kind == ChannelKind::Voice)
                            .ok_or_else(|| anyhow::anyhow!("no voice channel"))?;
                        println!("sharing a test picture in {}; Ctrl-C stops me", channel.name);
                        let switches = Switches { muted: true, deafened: false };
                        let (mut joined, updates) = Call::join(
                            &runtime, &api, &gateway, &chat, channel.id,
                            switches, VoiceSettings::default(), Box::new(Silence),
                        )?;
                        let share = Share {
                            screen: Box::new(TestPicture),
                            sound: Some(Box::new(TestSound)),
                            quality: QUALITY,
                        };
                        let info = StreamInfo { title: "Test picture".into(), sound: true };
                        joined.share(Some((share, info)), &gateway);
                        call = Some((joined, updates));
                    } else if let Some((call, _)) = &call
                        && let Err(ended) = call.event(&event, &chat)
                    {
                        anyhow::bail!("{ended:?}");
                    }
                }
                Some(GatewayUpdate::Unauthorized) | None => anyhow::bail!("couldn't connect"),
                Some(_) => {}
            },
            Some(update) = async {
                match &mut call {
                    Some((_, updates)) => updates.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                let (call, _) = call.as_mut().expect("it sent this");
                match call.update(update, &gateway) {
                    Ok(Some(hint)) => println!("{hint}"),
                    Ok(None) => {}
                    Err(ended) => anyhow::bail!("{ended:?}"),
                }
            }
        }
    }
}
