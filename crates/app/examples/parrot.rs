//! A parrot for trying voice alone: joins a voice channel and repeats
//! everything it hears two seconds later.
//!
//! ```sh
//! cargo run --release -p nerve-app --example parrot -- http://127.0.0.1:7878 polly password1
//! # no account yet? add an invite code:
//! cargo run --release -p nerve-app --example parrot -- http://127.0.0.1:7878 polly password1 p4hktykpjw
//! ```

use std::collections::VecDeque;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use nerve_app::client::{Api, Gateway, GatewayUpdate};
use nerve_app::state::{Change, Chat};
use nerve_app::voice::{Call, Switches};
use nerve_proto::ChannelKind;
use nerve_voice::devices::{AudioIo, Block, Playback};
use nerve_voice::{FRAME, NoiseSuppression, RATE, Update, VoiceSettings};
use tokio::sync::mpsc::UnboundedReceiver;

const DELAY_FRAMES: usize = 200;

/// "Speakers" wired to a "microphone", two seconds apart.
struct Echo;

impl AudioIo for Echo {
    fn start(
        self: Box<Self>,
        blocks: mpsc::Sender<Block>,
        playback: Arc<Playback>,
    ) -> Box<dyn Send> {
        std::thread::spawn(move || {
            let mut delayed: VecDeque<Vec<i16>> = vec![vec![0; FRAME]; DELAY_FRAMES].into();
            let start = Instant::now();
            for n in 1u32.. {
                let mut heard = [0.0; FRAME];
                playback.fill(&mut heard);
                delayed.push_back(heard.iter().map(|s| (s * 32_767.0) as i16).collect());
                let block = Block::Mic {
                    samples: delayed.pop_front().expect("never empty"),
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

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let [_, server, username, password, invite @ ..] = args.as_slice() else {
        anyhow::bail!("usage: parrot <server> <username> <password> [invite code]");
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
                        println!("joining {}; Ctrl-C stops me", channel.name);
                        let settings = VoiceSettings {
                            echo_cancellation: false,
                            noise_suppression: NoiseSuppression::Off,
                            auto_gain: false,
                            ..Default::default()
                        };
                        call = Some(Call::join(
                            &runtime, &api, &gateway, &chat, channel.id,
                            Switches::default(), settings, Box::new(Echo),
                        )?);
                    } else if let Some((call, _)) = &mut call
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
                if let Err(ended) = call.update(update, &gateway) {
                    anyhow::bail!("{ended:?}");
                }
            }
        }
    }
}
